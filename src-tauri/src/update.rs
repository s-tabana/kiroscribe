//! アプリ内更新。新しい版の確認（起動の少し後と、その後は定期的に）、見つけた更新の保持、
//! ダウンロード → 署名の確認 → インストールを行う。
//!
//! 更新の情報（`latest.json`）と配布物は上限つきで取得し（`update_trust::limited_fetch`）、追加の署名
//! （ML-DSA-65）と `tauri-plugin-updater` の署名の両方に合格した同じ配布物だけをインストールする。
//! 配布元と `tauri-plugin-updater` の公開鍵は `tauri.conf.json`、追加の署名の公開鍵はビルドに埋め込む。
//!
//! 設定「新しいバージョンを自動でインストールする」がオンのときは、見つけた更新を先にダウンロードして
//! 署名を確かめておき、邪魔にならないとき（[`AutoInstallInput`]）にインストールする。
//! オフのときに自動で行うのは確認までで、インストールは利用者の操作（`install_update`）で始める。

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use kiroscribe_core::debug_log::{
    ActiveWorkKind, AutoDecisionReason, ExitReason, LogEvent, UpdateFailureCause,
    UpdateFailureKind, UpdatePostponeReason,
};
use kiroscribe_core::error::{extract_os_error, IoErrorKind};
use kiroscribe_core::help::trim_release_body;
use kiroscribe_core::settings::Settings;
use kiroscribe_core::time::now_ms;
use kiroscribe_core::Database;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, State};
use tauri_plugin_updater::{Updater, UpdaterExt};
use tokio::sync::Notify;
use update_trust::{limited_fetch, public_key, Policy, Refusal, MAX_ARTIFACT_BYTES};

use crate::ai::AiState;
use crate::background::{self, POPUP_LABEL};
use crate::error::{CmdResult, CommandError};
use crate::recording::RecorderState;
use crate::runtime::AppHandle;
use crate::state::AppState;

pub const EVENT_UPDATE_STATUS: &str = "update-status";

/// 起動してから最初に確認するまでの時間（起動直後の処理と重ならないよう少し待つ）
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(20);
/// 確認の間隔
const CHECK_INTERVAL_MS: i64 = 6 * 60 * 60 * 1000;
/// 確認に失敗したとき（起動時にまだネットワークにつながっていない等）に、次に試すまでの間隔
const RETRY_INTERVAL_MS: i64 = 30 * 60 * 1000;
/// 確認する時刻になったか、自動でインストールしてよい状態になったかを調べる間隔
const POLL_INTERVAL: Duration = Duration::from_secs(60);
/// 更新の情報の確認と、配布物のダウンロードの時間の上限。本文の受け取りまでを含む
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// 全体の大きさが分からないダウンロードで、進み具合を知らせる間隔
const PROGRESS_STEP_BYTES: u64 = 512 * 1024;
/// 更新の取得の要求に付ける名前
const USER_AGENT: &str = concat!("Kiroscribe/", env!("CARGO_PKG_VERSION"));
/// 追加の署名の公開鍵（base64 の 1 行）。
const MLDSA65_PUBLIC_KEY: &str = include_str!("../../crates/update-trust/keys/mldsa65.pub");

/// 利用者の操作による更新のために再起動した印（settings テーブルのキー）と、その有効時間
const RESTART_MARKER_KEY: &str = "update.restart";
const RESTART_MARKER_TTL_MS: i64 = 10 * 60 * 1000;
/// 自動の更新のために再起動した印（手動の印とは別のキーにして、どちらか一方だけを残す）
const AUTO_RESTART_MARKER_KEY: &str = "update.autoRestart";
/// 自動でのインストールに失敗したバージョン（同じバージョンを自動で入れ直さない）
const AUTO_SKIP_KEY: &str = "update.autoSkip";
/// 自動で更新したことを、次にウィンドウを開いたときに知らせるためのバージョン
const NOTICE_KEY: &str = "update.notice";

const MSG_RECORDING: &str = "録音を停止してから更新してください";
const MSG_AI_BUSY: &str = "AI が議事録や回答を作成しています。終わってから更新してください";
const MSG_NO_UPDATE: &str = "新しいバージョンは見つかっていません。先に更新を確認してください";
const MSG_IN_PROGRESS: &str = "更新を実行中です";

/// 見つかった新しい版。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AvailableUpdate {
    pub version: String,
    /// リリースノートの本文（Markdown）
    pub notes: Option<String>,
    /// 公開日時（UNIX エポックからのミリ秒）
    pub published_at: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdatePhase {
    Idle,
    Downloading,
    /// ダウンロードと署名の確認が済み、インストーラを起動している
    Installing,
}

/// 画面に見せる更新の状態。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateStatus {
    /// 起動中の状態の変更順。応答と通知の到着順が逆でも、新しい状態を判別できる。
    pub revision: u64,
    /// 見つかった新しい版（なければ `None`）
    pub available: Option<AvailableUpdate>,
    /// 最後に確認できた時刻
    pub checked_at: Option<i64>,
    pub phase: UpdatePhase,
    pub downloaded_bytes: u64,
    /// ダウンロードする大きさ（サーバーが返さなければ `None`）
    pub total_bytes: Option<u64>,
    /// ダウンロードと署名の確認が済んでいて、メインウィンドウを閉じると自動でインストールする
    pub ready: bool,
}

/// 更新を受け入れる条件と、追加の署名の公開鍵。設定と `latest.json` では変えられない。
pub struct UpdateTrust(Policy);

impl UpdateTrust {
    /// 製品の条件。埋め込んだ公開鍵を読めなければ鍵が空になり、すべての更新を断る。
    pub fn product() -> Self {
        Self(Policy {
            product: "kiroscribe",
            os: "windows",
            arch: "x86_64",
            kind: "nsis",
            max_size: MAX_ARTIFACT_BYTES,
            public_keys: public_key(MLDSA65_PUBLIC_KEY).into_iter().collect(),
        })
    }

    /// 公開鍵を試験用のものに替えた条件。
    #[cfg(any(test, feature = "e2e"))]
    pub fn with_public_keys(public_keys: Vec<Vec<u8>>) -> Self {
        let mut trust = Self::product();
        trust.0.public_keys = public_keys;
        trust
    }
}

/// 更新の確認・ダウンロード・インストールの失敗。
#[derive(Debug)]
pub enum UpdateError {
    /// 通信、更新の情報の形式、更新のプラグインの失敗
    Updater(tauri_plugin_updater::Error),
    /// 追加の署名の検証で断った
    Refused { refusal: Refusal, version: String },
    /// 更新の情報が大きさの上限を超えた
    ManifestTooLarge,
}

impl From<tauri_plugin_updater::Error> for UpdateError {
    fn from(err: tauri_plugin_updater::Error) -> Self {
        Self::Updater(err)
    }
}

impl std::fmt::Display for UpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Updater(err) => err.fmt(f),
            Self::Refused { refusal, version } => write!(
                f,
                "追加の署名の検証で断りました（{refusal:?}、版 {version}）"
            ),
            Self::ManifestTooLarge => f.write_str("更新の情報が大きすぎます"),
        }
    }
}

/// 更新の取得元。プラグインの設定から読む。
struct Source {
    endpoint: Url,
    /// 転送先も含めて https だけにする。外すのは、設定 `dangerousInsecureTransportProtocol` が有効なときだけ
    https_only: bool,
}

impl Source {
    fn of(app: &AppHandle) -> Result<Self, tauri_plugin_updater::Error> {
        let config = app.config().plugins.0.get("updater");
        let endpoint = config
            .and_then(|config| config["endpoints"][0].as_str())
            .ok_or(tauri_plugin_updater::Error::EmptyEndpoints)?;
        let insecure =
            config.is_some_and(|config| config["dangerousInsecureTransportProtocol"] == true);
        Ok(Self {
            endpoint: Url::parse(endpoint)?,
            https_only: !insecure,
        })
    }
}

/// 取得の用途。時間の上限が違う。
#[derive(Debug, Clone, Copy)]
enum Purpose {
    Check,
    Download,
}

/// 取得元と、`purpose` の取得に使うクライアントを用意する。時間の上限は、ここだけで渡す。
fn source_and_client(
    app: &AppHandle,
    purpose: Purpose,
) -> Result<(Source, reqwest::Client), tauri_plugin_updater::Error> {
    let source = Source::of(app)?;
    let timeout = match purpose {
        Purpose::Check => CHECK_TIMEOUT,
        Purpose::Download => DOWNLOAD_TIMEOUT,
    };
    let client = limited_fetch::client_builder(timeout, source.https_only)
        .user_agent(USER_AGENT)
        .build()?;
    #[cfg(all(test, feature = "e2e"))]
    app.state::<UpdateState>().record_client(&client);
    Ok((source, client))
}

/// https だけにするとき、配布物の URL が https でなければ断る。
fn require_https(url: &Url, https_only: bool) -> Result<(), tauri_plugin_updater::Error> {
    if https_only && url.scheme() != "https" {
        return Err(tauri_plugin_updater::Error::InsecureTransportProtocol);
    }
    Ok(())
}

/// 追加の署名の検証に合格した更新と、その配布物。取得とインストールは、ここの型からだけ行う。
pub(crate) mod verified {
    use std::sync::Arc;

    use kiroscribe_core::debug_log::LogEvent;
    use semver::Version;
    use serde_json::Value;
    use tauri_plugin_updater::{Error as UpdaterError, Update, Updater};
    use update_trust::limited_fetch::{self, FetchError};
    use update_trust::{Policy, Refusal, Statement, MAX_MANIFEST_BYTES};

    use super::{
        refusal_cause, require_https, update_notes, AvailableUpdate, Candidate, Source, UpdateError,
    };

    /// 追加の署名の検証に合格した更新。更新のプラグインの `Update` と記述を 1 組で持つ。
    #[derive(Clone)]
    pub struct VerifiedUpdate {
        update: Update,
        statement: Statement,
    }

    /// ダウンロードして両方の署名を確かめた配布物と、その記述。
    pub struct Package {
        statement: Statement,
        bytes: Vec<u8>,
    }

    /// 更新の情報を確かめた結果。
    pub enum Checked<U = VerifiedUpdate> {
        /// 両方の署名の検証に進める新しい版がある。
        Available(U),
        /// 新しい版が無い。`self_check` は、更新の情報が今と同じ版を示すときの追加の署名の検証の結果。
        UpToDate {
            self_check: Option<Result<(), Refusal>>,
        },
    }

    impl<U> Checked<U> {
        /// 見つけた更新と、記録する自己確認の結果に分ける。自己確認の結果は、更新の状態には使わない。
        pub fn into_parts(self, current: &str) -> (Option<U>, Option<LogEvent>) {
            match self {
                Self::Available(update) => (Some(update), None),
                Self::UpToDate { self_check } => (
                    None,
                    self_check.map(|result| LogEvent::UpdateSelfChecked {
                        version: current.to_string(),
                        refusal: result.err().map(refusal_cause),
                    }),
                ),
            }
        }
    }

    /// `latest.json` を取得して、追加の署名を確かめ、更新を選ぶ。
    pub(super) async fn check(
        updater: &Updater,
        client: &reqwest::Client,
        source: &Source,
        policy: &Policy,
        current: &Version,
    ) -> Result<Checked, UpdateError> {
        let body = limited_fetch::fetch(
            client,
            source.endpoint.clone(),
            "application/json",
            MAX_MANIFEST_BYTES,
            |_, _| {},
        )
        .await
        .map_err(|err| match err {
            FetchError::Http(err) => UpdaterError::Reqwest(err).into(),
            FetchError::Status(_) => UpdaterError::ReleaseNotFound.into(),
            FetchError::TooLarge => UpdateError::ManifestTooLarge,
        })?;
        let manifest: Value = serde_json::from_slice(&body).map_err(UpdaterError::Serialization)?;
        let announced = manifest["version"].as_str().unwrap_or_default();
        let Some(update) = updater.restore_update(manifest.clone())? else {
            let self_check = (announced == current.to_string())
                .then(|| policy.inspect(manifest.get("mldsa65"), current));
            return Ok(Checked::UpToDate { self_check });
        };
        require_https(&update.download_url, source.https_only)?;
        let statement = policy
            .verify(manifest.get("mldsa65"), announced, current)
            .map_err(|refusal| UpdateError::Refused {
                refusal,
                version: update.version.clone(),
            })?;
        Ok(Checked::Available(VerifiedUpdate { update, statement }))
    }

    impl VerifiedUpdate {
        pub fn version(&self) -> &str {
            &self.update.version
        }

        pub fn describe(&self) -> AvailableUpdate {
            AvailableUpdate {
                version: self.update.version.clone(),
                notes: update_notes(self.update.body.as_deref()),
                published_at: self.update.date.map(|date| date.unix_timestamp() * 1000),
            }
        }

        /// 配布物を取得し、更新のプラグインの署名の検証と、記述の大きさと SHA-512 の照合を行う。
        /// 記述の大きさを超える分は、メモリに加える前に中止する。
        pub async fn download(
            &self,
            client: &reqwest::Client,
            progress: impl FnMut(usize, Option<u64>),
        ) -> Result<Package, UpdateError> {
            // 記述の大きさは、検証の条件の上限（200 MiB）以下
            let limit = usize::try_from(self.statement.size()).unwrap_or(usize::MAX);
            let bytes = limited_fetch::fetch(
                client,
                self.update.download_url.clone(),
                "application/octet-stream",
                limit,
                progress,
            )
            .await
            .map_err(|err| match err {
                FetchError::Http(err) => UpdaterError::Reqwest(err).into(),
                FetchError::Status(status) => {
                    UpdaterError::Network(format!("Download request failed with status: {status}"))
                        .into()
                }
                FetchError::TooLarge => self.refused(Refusal::Artifact),
            })?;
            self.update.verify(&bytes)?;
            self.check_artifact(&bytes)?;
            Ok(Package {
                statement: self.statement.clone(),
                bytes,
            })
        }

        /// 起動の直前に記述と照合してから、インストーラを起動する。
        /// 更新のプラグインも、起動の前に署名をもう一度確かめる。
        pub fn install(&self, package: &Package) -> Result<(), UpdateError> {
            self.check_artifact(&package.bytes)?;
            Ok(self.update.install(&package.bytes)?)
        }

        fn check_artifact(&self, bytes: &[u8]) -> Result<(), UpdateError> {
            self.statement
                .check_artifact(bytes)
                .map_err(|refusal| self.refused(refusal))
        }

        fn refused(&self, refusal: Refusal) -> UpdateError {
            UpdateError::Refused {
                refusal,
                version: self.update.version.clone(),
            }
        }
    }

    impl Candidate for VerifiedUpdate {
        type Package = Arc<Package>;

        fn accepts(&self, package: &Self::Package) -> bool {
            self.statement == package.statement
        }
    }

    #[cfg(test)]
    impl Package {
        /// ダウンロードの後に、保持しているバイト列が変わった状態にする。
        pub fn flip_first_byte(&mut self) {
            self.bytes[0] ^= 1;
        }
    }
}

use verified::{Checked, Package, VerifiedUpdate};

/// 見つけた更新（実際は [`VerifiedUpdate`]）と、ダウンロードした配布物の組み合わせ。
pub trait Candidate: Clone {
    type Package: Clone;

    /// ダウンロード済みの配布物を、この更新にも使えるか。版が同じでも、署名された記述が違えば使えない。
    fn accepts(&self, package: &Self::Package) -> bool;
}

struct CheckOutcome {
    status: UpdateStatus,
    recorded: bool,
}

/// 更新の状態と、見つけた更新（`U`。実際は [`VerifiedUpdate`]）を持つ。
/// テストでは `U` を別の型にして、状態の移り変わりだけを確かめる。
pub struct Tracker<U: Candidate> {
    status: UpdateStatus,
    pending: Option<U>,
    /// `pending` をダウンロードしたもの（自動でインストールするために持っておく）
    package: Option<U::Package>,
    /// 設定「新しいバージョンを自動でインストールする」
    auto_update: bool,
    /// ダウンロードかインストールに失敗したため、次の確認が成功するまで自動では再試行しない
    auto_failed: bool,
    /// 自動では入れないバージョン（前に自動でインストールして、更新できていなかった）
    auto_skip: Option<String>,
    /// 確認の開始順。時計の変更や同時刻の開始に影響されない。
    last_started_check: u64,
    /// 結果を記録した確認の開始番号。失敗した確認では進めない。
    last_recorded_check: u64,
    last_attempt_ms: Option<i64>,
    last_attempt_ok: bool,
    /// 最後に画面へ知らせた進み具合（割合、または PROGRESS_STEP_BYTES 単位）
    last_progress_step: u64,
}

impl<U: Candidate> Default for Tracker<U> {
    fn default() -> Self {
        Self {
            status: UpdateStatus {
                revision: 0,
                available: None,
                checked_at: None,
                phase: UpdatePhase::Idle,
                downloaded_bytes: 0,
                total_bytes: None,
                ready: false,
            },
            pending: None,
            package: None,
            auto_update: false,
            auto_failed: false,
            auto_skip: None,
            last_started_check: 0,
            last_recorded_check: 0,
            last_attempt_ms: None,
            last_attempt_ok: false,
            last_progress_step: 0,
        }
    }
}

impl<U: Candidate> Tracker<U> {
    /// 自動更新の設定と、自動では入れないバージョンを指定して作る。
    pub fn new(auto_update: bool, auto_skip: Option<String>) -> Self {
        Self {
            auto_update,
            auto_skip,
            ..Self::default()
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.status.clone()
    }

    fn set_phase(&mut self, phase: UpdatePhase) {
        self.status.revision += 1;
        self.status.phase = phase;
    }

    fn set_package(&mut self, package: Option<U::Package>) {
        if self.status.ready != package.is_some() {
            self.status.revision += 1;
            self.status.ready = package.is_some();
        }
        self.package = package;
    }

    fn reset_progress(&mut self) {
        self.status.downloaded_bytes = 0;
        self.status.total_bytes = None;
        self.last_progress_step = 0;
    }

    /// 自動更新の設定を切り替える。変わったときだけ、新しい状態を返す。
    /// オフにしたら、ダウンロードしてあるファイルを捨てる（待っている自動インストールをやめる）。
    pub fn set_auto_update(&mut self, enabled: bool) -> Option<UpdateStatus> {
        if self.auto_update == enabled {
            return None;
        }
        self.auto_update = enabled;
        self.auto_failed = false;
        if !enabled {
            self.set_package(None);
        }
        Some(self.status())
    }

    fn installing(&self) -> bool {
        self.status.phase != UpdatePhase::Idle
    }

    /// 自動確認をする時刻か。
    pub fn check_due(&self, now_ms: i64) -> bool {
        if self.installing() {
            return false;
        }
        let interval = if self.last_attempt_ok {
            CHECK_INTERVAL_MS
        } else {
            RETRY_INTERVAL_MS
        };
        match self.last_attempt_ms {
            None => true,
            // 時計が戻された場合（now < last）も確認する
            Some(last) => !(0..interval).contains(&(now_ms - last)),
        }
    }

    /// 確認を始め、開始順に番号を返す。インストール中は始めない。
    fn begin_check(&mut self, now_ms: i64) -> Option<u64> {
        if self.installing() {
            return None;
        }
        self.last_started_check += 1;
        self.last_attempt_ms = Some(now_ms);
        self.last_attempt_ok = false;
        Some(self.last_started_check)
    }

    /// インストール中や、後から始めた確認の結果を記録済みの場合は、現在の状態だけを返す。
    fn record_check(
        &mut self,
        check_id: u64,
        found: Option<(AvailableUpdate, U)>,
        now_ms: i64,
    ) -> CheckOutcome {
        let recorded = !self.installing() && check_id > self.last_recorded_check;
        if recorded {
            self.last_recorded_check = check_id;
            self.last_attempt_ok = check_id == self.last_started_check;
            self.auto_failed = false;
            self.status.revision += 1;
            self.status.checked_at = Some(now_ms);
            // 別のバージョンに変わったら（なくなった場合も）、ダウンロードしてあるファイルは使わない。
            // 同じバージョンでも、署名された記述が変わったら使わない
            let reusable = match (&self.status.available, &self.package, &found) {
                (Some(known), Some(package), Some((available, update))) => {
                    known.version == available.version && update.accepts(package)
                }
                _ => false,
            };
            if !reusable {
                self.set_package(None);
            }
            match found {
                Some((available, update)) => {
                    self.status.available = Some(available);
                    self.pending = Some(update);
                }
                None => {
                    self.status.available = None;
                    self.pending = None;
                }
            }
        }
        CheckOutcome {
            status: self.status(),
            recorded,
        }
    }

    /// 自動のダウンロードを始める。設定がオンで、まだダウンロードしていない更新があるときだけ、その更新を返す。
    pub fn begin_background_download(&mut self) -> Option<U> {
        if !self.auto_update || self.auto_failed || self.installing() || self.package.is_some() {
            return None;
        }
        let version = &self.status.available.as_ref()?.version;
        if self.auto_skip.as_ref() == Some(version) {
            return None;
        }
        let update = self.pending.clone()?;
        self.set_phase(UpdatePhase::Downloading);
        self.reset_progress();
        Some(update)
    }

    /// 自動のダウンロードが終わった（署名の確認も済んでいる）。ファイルを持っておき、インストールできるときを待つ。
    pub fn finish_background_download(&mut self, package: U::Package) -> UpdateStatus {
        self.set_phase(UpdatePhase::Idle);
        self.reset_progress();
        // ダウンロード中に設定がオフになっていたら、持たない
        if self.auto_update {
            self.set_package(Some(package));
        }
        self.status()
    }

    /// 自動のダウンロードかインストールに失敗した。次に確認できるまで、自動では試さない（利用者の操作では試せる）。
    pub fn fail_auto(&mut self) -> UpdateStatus {
        self.record_failure();
        self.abort_install()
    }

    /// 設定「新しいバージョンを自動でインストールする」がオンか。
    pub fn auto_update(&self) -> bool {
        self.auto_update
    }

    /// 更新の失敗後、次の確認まで自動での再試行を止めているか。
    pub fn auto_failed(&self) -> bool {
        self.auto_failed
    }

    /// このバージョンを、自動では入れないことになっているか。
    pub fn skips_version(&self, version: &str) -> bool {
        self.auto_skip.as_deref() == Some(version)
    }

    /// 自動のダウンロードの最中か。
    pub fn downloading(&self) -> bool {
        self.status.phase == UpdatePhase::Downloading
    }

    /// インストールを待っている、ダウンロード済みの更新があるか（ダウンロードやインストールの最中は `false`）。
    pub fn downloaded(&self) -> bool {
        self.package.is_some() && !self.installing()
    }

    /// 自動のインストールを始める。設定がオンで、ダウンロード済みの更新があるときだけ、その更新とファイルを返す。
    pub fn begin_auto_install(&mut self) -> Option<(U, U::Package)> {
        if !self.auto_update || !self.downloaded() {
            return None;
        }
        let update = self.pending.clone()?;
        let package = self.package.clone()?;
        self.set_phase(UpdatePhase::Installing);
        Some((update, package))
    }

    /// 利用者の操作でインストールを始める。見つけてある更新と、ダウンロード済みならそのファイルを返す
    /// （なければ、ダウンロード中の状態にする）。
    pub fn begin_install(&mut self) -> Result<(U, Option<U::Package>), String> {
        if self.installing() {
            return Err(MSG_IN_PROGRESS.to_string());
        }
        let update = self
            .pending
            .clone()
            .ok_or_else(|| MSG_NO_UPDATE.to_string())?;
        self.set_phase(match self.package {
            Some(_) => UpdatePhase::Installing,
            None => UpdatePhase::Downloading,
        });
        self.reset_progress();
        Ok((update, self.package.clone()))
    }

    /// 手動・自動ともに失敗したファイルを破棄し、次の確認が成功するまで自動での再試行を止める。
    fn record_failure(&mut self) {
        self.auto_failed = true;
        self.set_package(None);
    }

    /// ダウンロードの進み具合を足す。画面へ知らせるほど進んだとき（1% ごと）だけ状態を返す。
    pub fn add_progress(
        &mut self,
        chunk_bytes: u64,
        total_bytes: Option<u64>,
    ) -> Option<UpdateStatus> {
        if self.status.phase != UpdatePhase::Downloading {
            return None;
        }
        // 通知しない範囲の進捗も、画面が状態を読み直すと取得できる。
        self.status.revision += 1;
        self.status.downloaded_bytes += chunk_bytes;
        self.status.total_bytes = total_bytes.filter(|total| *total > 0);
        let step = match self.status.total_bytes {
            Some(total) => self.status.downloaded_bytes.min(total) * 100 / total,
            None => self.status.downloaded_bytes / PROGRESS_STEP_BYTES,
        };
        if step == self.last_progress_step {
            return None;
        }
        self.last_progress_step = step;
        Some(self.status())
    }

    pub fn begin_installing(&mut self) -> UpdateStatus {
        self.set_phase(UpdatePhase::Installing);
        self.status()
    }

    /// インストールをやめる（失敗・中止）。見つけた更新は残すので、もう一度試せる。
    pub fn abort_install(&mut self) -> UpdateStatus {
        self.set_phase(UpdatePhase::Idle);
        self.reset_progress();
        self.status()
    }
}

pub struct UpdateState {
    tracker: Mutex<Tracker<VerifiedUpdate>>,
    /// 最後にログへ書いた自動インストールの判断（理由と、対象のバージョン）
    last_decision: Mutex<Option<(&'static str, String)>>,
    /// 次の定期的な判定を待たずに、自動更新の処理を進めたいときに知らせる
    wake: Notify,
    /// 取得のために作ったクライアントの設定。テストで時間の上限を調べる
    #[cfg(all(test, feature = "e2e"))]
    clients: Mutex<Vec<String>>,
}

impl UpdateState {
    pub fn new(auto_update: bool, auto_skip: Option<String>) -> Self {
        Self {
            tracker: Mutex::new(Tracker::new(auto_update, auto_skip)),
            last_decision: Mutex::new(None),
            wake: Notify::new(),
            #[cfg(all(test, feature = "e2e"))]
            clients: Mutex::default(),
        }
    }

    #[cfg(all(test, feature = "e2e"))]
    fn record_client(&self, client: &reqwest::Client) {
        self.clients.lock().unwrap().push(format!("{client:?}"));
    }

    /// 取得のために作ったクライアントの設定を、作った順に返す。
    #[cfg(all(test, feature = "e2e"))]
    pub(crate) fn built_clients(&self) -> Vec<String> {
        self.clients.lock().unwrap().clone()
    }

    fn lock(&self) -> MutexGuard<'_, Tracker<VerifiedUpdate>> {
        self.tracker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 自動確認をする時刻か。
    #[cfg(test)]
    pub(crate) fn check_due(&self, now_ms: i64) -> bool {
        self.lock().check_due(now_ms)
    }
}

/// 設定の変更を反映する。再起動しなくても効くよう、オフにしたら待っている自動インストールをやめ、
/// オンにしたら見つけてある更新のダウンロードをすぐ始める。
pub fn apply_settings(app: &AppHandle, settings: &Settings) {
    let state = app.state::<UpdateState>();
    let changed = state.lock().set_auto_update(settings.auto_update);
    if let Some(status) = changed {
        emit_status(app, &status);
        state.wake.notify_one();
    }
}

fn emit_status(app: &AppHandle, status: &UpdateStatus) {
    let _ = app.emit(EVENT_UPDATE_STATUS, status.clone());
}

fn update_notes(body: Option<&str>) -> Option<String> {
    body.map(trim_release_body)
        .filter(|body| !body.is_empty())
        .map(str::to_owned)
}

/// 配布元と公開鍵は `tauri.conf.json` のものを使う
/// （E2E テスト用のビルドでは、起動の前に `e2e::prepare` が模擬の配布元と試験用の鍵に書き換えている）。
fn build_updater(app: &AppHandle) -> tauri_plugin_updater::Result<Updater> {
    let builder = app.updater_builder();
    #[cfg(windows)]
    let builder = {
        let app = app.clone();
        builder.on_before_exit(move || prepare_installer_launch(&app))
    };
    builder.build()
}

#[cfg(any(windows, test))]
fn prepare_installer_launch(app: &AppHandle) {
    // 起動に失敗しても動作を続けるため、ウィンドウと Tauri のリソースを維持する。
    #[cfg(windows)]
    background::set_tray_visible(app, false);

    // Windows ではインストーラを起動すると RunEvent::Exit を通らずに終了する。
    crate::debug::record(
        app,
        LogEvent::AppExit {
            reason: Some(ExitReason::Update),
        },
    );
    crate::lifecycle::mark_clean_exit_for_app(app, ExitReason::Update);
}

/// 起動してから最初に確認するまでの時間。
pub(crate) fn first_check_delay() -> Duration {
    #[cfg(feature = "e2e")]
    if let Some(delay) = crate::e2e::update_first_check_delay() {
        return delay;
    }
    FIRST_CHECK_DELAY
}

/// 更新の情報を取得し、追加の署名を確かめる。
pub(crate) async fn fetch_latest(app: &AppHandle) -> Result<Checked, UpdateError> {
    let updater = build_updater(app)?;
    let (source, client) = source_and_client(app, Purpose::Check)?;
    let trust = app.state::<UpdateTrust>();
    verified::check(
        &updater,
        &client,
        &source,
        &trust.0,
        &app.package_info().version,
    )
    .await
}

/// 新しい版があるか確認して、状態を更新する。
async fn check(app: &AppHandle) -> Result<CheckOutcome, UpdateError> {
    let state = app.state::<UpdateState>();
    let check_id = {
        let mut tracker = state.lock();
        match tracker.begin_check(now_ms()) {
            Some(id) => id,
            None => {
                return Ok(CheckOutcome {
                    status: tracker.status(),
                    recorded: false,
                })
            }
        }
    };
    let current = app.package_info().version.to_string();
    let found = match fetch_latest(app).await {
        Ok(found) => found,
        Err(err) => {
            log_failure(app, UpdateFailureStage::Check, None, &err);
            return Err(err);
        }
    };
    let (found, self_check) = found.into_parts(&current);
    if let Some(event) = self_check {
        crate::debug::record(app, event);
    }
    crate::debug::record(
        app,
        LogEvent::UpdateChecked {
            current,
            available: found.as_ref().map(|update| update.version().to_string()),
        },
    );
    let found = found.map(|update| (update.describe(), update));
    let outcome = state.lock().record_check(check_id, found, now_ms());
    if outcome.recorded {
        emit_status(app, &outcome.status);
    }
    Ok(outcome)
}

/// 起動の少し後と、その後は 6 時間ごとに新しい版を確認する。設定がオンなら、見つけた更新の
/// ダウンロードと、邪魔にならないときのインストールもここから行う。
/// 失敗（オフライン・この環境向けの配布がない等）は画面に出さず、次の機会に確かめ直す。
pub fn spawn_auto_check(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(first_check_delay()).await;
        loop {
            let due = app.state::<UpdateState>().lock().check_due(now_ms());
            if due {
                if let Err(err) = check(&app).await {
                    eprintln!("更新を確認できませんでした: {err}");
                }
            }
            auto_update_step(&app).await;
            let state = app.state::<UpdateState>();
            // PC のスリープをまたいでも遅れすぎないよう、長い sleep 1 回にせず、短い間隔で確かめ直す
            tokio::select! {
                () = tokio::time::sleep(POLL_INTERVAL) => {}
                () = state.wake.notified() => {}
            }
        }
    });
}

/// 自動でインストールするかどうかを決める材料。ログに、見送った理由を残すためにも使う。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoInstallInput {
    pub has_update: bool,
    pub auto_update: bool,
    /// 見つかっている版を、自動では入れないことになっている
    pub version_skipped: bool,
    pub auto_failed: bool,
    pub downloading: bool,
    pub downloaded: bool,
    pub recording: bool,
    pub ai_busy: bool,
    /// OS が表示中と返したか。`None` は判定できない
    pub window_visible: Option<bool>,
    pub popup_open: bool,
}

/// 自動で入れるかどうかと、その理由。`reason` はログに書く決まった名前。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoInstallDecision {
    pub install: bool,
    pub reason: &'static str,
    /// 新しい版があるときだけログに書く（無いあいだは書かない）
    pub report: bool,
}

impl AutoInstallInput {
    /// 入れるか、見送るか。見送る理由は、この順で最初に当てはまるものだけを返す。
    /// ウィンドウの表示が判定できないときは、表示しているものとして見送る。
    pub fn decide(self) -> AutoInstallDecision {
        let reason = if !self.auto_update {
            "autoOff"
        } else if self.version_skipped {
            "versionSkipped"
        } else if self.auto_failed {
            "waitingAfterFailure"
        } else if self.downloading {
            "downloading"
        } else if !self.downloaded {
            "notDownloaded"
        } else if self.recording {
            "recording"
        } else if self.ai_busy {
            "aiBusy"
        } else if self.window_visible.is_none() {
            "windowUnknown"
        } else if self.window_visible == Some(true) {
            "windowVisible"
        } else if self.popup_open {
            "popupOpen"
        } else {
            "ready"
        };
        AutoInstallDecision {
            install: reason == "ready",
            reason,
            report: self.has_update || self.downloading || self.downloaded || self.auto_failed,
        }
    }
}

/// ログに残す、いまの自動インストールの判断。
/// ウィンドウの問い合わせは、更新の状態のロックを持たずに行う（画面の処理がロックを待たないように）。
pub(crate) async fn auto_install_input(app: &AppHandle) -> (AutoInstallInput, Option<String>) {
    let recording = app.state::<RecorderState>().busy_note_id().await.is_some();
    let (version, auto_update, version_skipped, auto_failed, downloading, downloaded) = {
        let state = app.state::<UpdateState>();
        let tracker = state.lock();
        let version = tracker
            .status()
            .available
            .as_ref()
            .map(|update| update.version.clone());
        let version_skipped = version
            .as_deref()
            .is_some_and(|version| tracker.skips_version(version));
        (
            version,
            tracker.auto_update(),
            version_skipped,
            tracker.auto_failed(),
            tracker.downloading(),
            tracker.downloaded(),
        )
    };
    let input = AutoInstallInput {
        has_update: version.is_some(),
        auto_update,
        version_skipped,
        auto_failed,
        downloading,
        downloaded,
        recording,
        ai_busy: app.state::<AiState>().is_busy(),
        window_visible: background::main_window_visibility(app),
        popup_open: app.get_webview_window(POPUP_LABEL).is_some(),
    };
    (input, version)
}

/// 判断の理由が、対象のバージョンごとに変わったときだけ書く。
fn log_auto_decision(app: &AppHandle, input: &AutoInstallInput, version: Option<&str>) {
    let decision = input.decide();
    if !decision.report {
        return;
    }
    let version_key = version.unwrap_or("").to_string();
    let state = app.state::<UpdateState>();
    let mut last = state
        .last_decision
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if *last == Some((decision.reason, version_key.clone())) {
        return;
    }
    *last = Some((decision.reason, version_key));
    let reason = AutoDecisionReason::parse(decision.reason).unwrap_or(AutoDecisionReason::AutoOff);
    crate::debug::record(
        app,
        LogEvent::UpdateAutoDecision {
            install: decision.install,
            reason,
            auto: input.auto_update,
            downloaded: input.downloaded,
            downloading: input.downloading,
            recording: input.recording,
            ai_busy: input.ai_busy,
            window_known: input.window_visible.is_some(),
            window_visible: input.window_visible,
            popup_open: input.popup_open,
            version_skipped: input.version_skipped,
            version: version.map(str::to_string),
        },
    );
}

/// 自動更新を 1 歩進める。まだなら更新をダウンロードして署名を確かめ、インストールしてよい状態なら
/// インストールする。よくなければ何もせず、次に呼ばれたときに判定し直す。
/// 入れるか見送るかは、理由が変わったときにログへ書く。
/// 失敗は画面に出さない（次に確認できたときに、ダウンロードからやり直す）。
pub(crate) async fn auto_update_step(app: &AppHandle) {
    let state = app.state::<UpdateState>();
    let to_download = state.lock().begin_background_download();
    if let Some(update) = to_download {
        let (input, version) = auto_install_input(app).await;
        log_auto_decision(app, &input, version.as_deref());
        emit_status(app, &state.lock().status());
        let status = match download(app, &update).await {
            Ok(package) => state.lock().finish_background_download(package),
            Err(err) => {
                eprintln!("更新をダウンロードできませんでした: {err}");
                log_failure(app, UpdateFailureStage::Download, Some(true), &err);
                state.lock().fail_auto()
            }
        };
        emit_status(app, &status);
    }

    if state.lock().downloaded() {
        background::wait_for_settings(app).await;
    }
    // インストーラを起動する直前の状態で判定する（ダウンロード中に録音が始まった・ウィンドウを開いた等）
    let (input, version) = auto_install_input(app).await;
    log_auto_decision(app, &input, version.as_deref());
    if !input.decide().install {
        return;
    }
    let Some((update, package)) = state.lock().begin_auto_install() else {
        return;
    };
    let _work = crate::lifecycle::track_work(app, ActiveWorkKind::UpdateInstalling);
    emit_status(app, &state.lock().status());
    let current_version = app.package_info().version.to_string();
    crate::debug::record(
        app,
        LogEvent::UpdateInstalling {
            auto: true,
            from: current_version.clone(),
            to: update.version().to_string(),
        },
    );
    mark_auto_restart(
        &app.state::<AppState>().db(),
        &current_version,
        update.version(),
        now_ms(),
    );
    // `install` は、渡したファイルを記述と署名でもう一度確かめてからインストーラを起動する
    if let Err(err) = update.install(&package) {
        handle_install_failure(app, Restart::Auto, &err);
        eprintln!("更新を自動でインストールできませんでした: {err}");
        let status = state.lock().fail_auto();
        emit_status(app, &status);
        let (input, version) = auto_install_input(app).await;
        log_auto_decision(app, &input, version.as_deref());
        return;
    }
    // Windows ではここに来ない（インストーラの起動後にプロセスが終了する）
    crate::lifecycle::set_exit_reason(app, ExitReason::Update);
    app.restart()
}

/// 追加の署名の検証で断ったときに見せる文。
fn refusal_message(refusal: Refusal) -> &'static str {
    match refusal {
        Refusal::Envelope => "追加の署名がないか、形式が正しくありません",
        Refusal::Signature => "追加の署名を確認できませんでした",
        Refusal::Format => "更新情報の形式に対応していません。手動で更新してください",
        Refusal::Product | Refusal::Channel | Refusal::Target => {
            "別のアプリか別の環境向けの更新のため、中止しました"
        }
        Refusal::VersionMismatch => "署名された内容と更新情報の版が一致しません",
        Refusal::NotNewer => "今の版より新しくない更新のため、中止しました",
        Refusal::Size => "更新ファイルが大きすぎるため、中止しました",
        Refusal::Artifact => "取得したファイルが、署名された内容と一致しません",
    }
}

/// 追加の署名の検証で断った理由の、ログでの分類。
fn refusal_cause(refusal: Refusal) -> UpdateFailureCause {
    match refusal {
        Refusal::Envelope => UpdateFailureCause::Envelope,
        Refusal::Signature => UpdateFailureCause::Signature,
        Refusal::Format => UpdateFailureCause::Format,
        Refusal::Product => UpdateFailureCause::Product,
        Refusal::Channel => UpdateFailureCause::Channel,
        Refusal::Target => UpdateFailureCause::Target,
        Refusal::VersionMismatch => UpdateFailureCause::VersionMismatch,
        Refusal::NotNewer => UpdateFailureCause::NotNewer,
        Refusal::Size => UpdateFailureCause::Size,
        Refusal::Artifact => UpdateFailureCause::Artifact,
    }
}

/// 手動の確認で見せるメッセージ。
fn check_error_message(err: &UpdateError) -> String {
    use tauri_plugin_updater::Error;
    let err = match err {
        UpdateError::Refused { refusal, .. } => return refusal_message(*refusal).into(),
        UpdateError::ManifestTooLarge => return format!("更新を確認できませんでした: {err}"),
        UpdateError::Updater(err) => err,
    };
    match err {
        Error::Reqwest(_) | Error::Network(_) => {
            "更新を確認できませんでした。インターネット接続を確認して、もう一度お試しください".into()
        }
        Error::ReleaseNotFound => {
            "更新の情報を取得できませんでした。まだリリースが公開されていないか、一時的に取得できない状態です".into()
        }
        Error::TargetNotFound(_)
        | Error::TargetsNotFound(_)
        | Error::UnsupportedOs
        | Error::UnsupportedArch => "このパソコンの環境向けの更新は配布されていません".into(),
        other => format!("更新を確認できませんでした: {other}"),
    }
}

fn install_error_message(err: &UpdateError) -> String {
    use tauri_plugin_updater::Error;
    let err = match err {
        UpdateError::Refused { refusal, .. } => return refusal_message(*refusal).into(),
        UpdateError::ManifestTooLarge => {
            return format!("更新をインストールできませんでした: {err}")
        }
        UpdateError::Updater(err) => err,
    };
    match err {
        Error::Reqwest(_) | Error::Network(_) => {
            "更新をダウンロードできませんでした。インターネット接続を確認して、もう一度お試しください".into()
        }
        Error::Minisign(_)
        | Error::Base64(_)
        | Error::SignatureUtf8(_)
        | Error::SignedVersionMismatch { .. }
        | Error::MissingSignedVersion => {
            "ダウンロードしたファイルの署名を確認できなかったため、更新を中止しました".into()
        }
        other => format!("更新をインストールできませんでした: {other}"),
    }
}

/// 更新による再起動の種類。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restart {
    /// 利用者の操作（［更新して再起動］など）による更新
    Manual,
    /// 自動の更新
    Auto,
}

/// 自動の更新の前に残す印。
#[derive(Debug, Serialize, Deserialize)]
struct AutoRestartMarker {
    /// 更新する前のバージョン
    from: String,
    /// インストールしようとしたバージョン
    to: String,
    at: i64,
}

fn is_fresh(marked_at: i64, now_ms: i64) -> bool {
    (0..=RESTART_MARKER_TTL_MS).contains(&(now_ms - marked_at))
}

/// 利用者の操作による更新のために再起動することを記録する。インストーラは更新前と同じ引数で起動し直すので、
/// Windows の起動時に自動起動していた場合（`--autostart`）は、そのままだとウィンドウが出ず、更新できたか分からない。
pub fn mark_restart(db: &Database, now_ms: i64) {
    clear_restart_markers(db);
    let _ = db.set_value(RESTART_MARKER_KEY, &now_ms.to_string());
}

/// 自動の更新のために再起動することを記録する。インストーラは更新前と同じ引数で起動し直すので、
/// ウィンドウを閉じてトレイにいた場合（`--autostart` なしで起動していた）は、そのままだとウィンドウが出てしまう。
pub fn mark_auto_restart(db: &Database, from: &str, to: &str, now_ms: i64) {
    clear_restart_markers(db);
    let marker = AutoRestartMarker {
        from: from.to_string(),
        to: to.to_string(),
        at: now_ms,
    };
    if let Ok(json) = serde_json::to_string(&marker) {
        let _ = db.set_value(AUTO_RESTART_MARKER_KEY, &json);
    }
}

fn clear_restart_markers(db: &Database) {
    let _ = db.delete_value(RESTART_MARKER_KEY);
    let _ = db.delete_value(AUTO_RESTART_MARKER_KEY);
}

fn handle_install_failure(app: &AppHandle, restart: Restart, err: &UpdateError) {
    {
        let state = app.state::<AppState>();
        let db = state.db();
        clear_restart_markers(&db);
        crate::lifecycle::restore_running_state(app, &db);
    }
    log_failure(
        app,
        UpdateFailureStage::Install,
        Some(restart == Restart::Auto),
        err,
    );
    #[cfg(windows)]
    {
        background::set_tray_visible(app, true);
        if restart == Restart::Manual {
            background::show_main(app);
        }
    }
}

/// 更新の直後の起動かどうかを調べる（印は 1 回で消す。古い印では、更新の直後として扱わない）。
///
/// 自動の更新の印があれば、いまのバージョンと比べて結果を残す。
/// - 更新できていた: 次にウィンドウを開いたときに知らせるよう、バージョンを記録する
/// - 更新できていなかった（インストーラが失敗した等）: そのバージョンを自動で入れるのを繰り返さないよう記録する
pub fn take_restart(db: &Database, current_version: &str, now_ms: i64) -> Option<Restart> {
    let manual = db.get_value(RESTART_MARKER_KEY).ok().flatten();
    let auto = db.get_value(AUTO_RESTART_MARKER_KEY).ok().flatten();
    clear_restart_markers(db);

    if let Some(marker) = auto.and_then(|raw| serde_json::from_str::<AutoRestartMarker>(&raw).ok())
    {
        if marker.from == current_version {
            let _ = db.set_value(AUTO_SKIP_KEY, &marker.to);
        } else {
            let _ = db.set_value(NOTICE_KEY, current_version);
            if is_fresh(marker.at, now_ms) {
                return Some(Restart::Auto);
            }
        }
    }
    manual
        .and_then(|raw| raw.parse::<i64>().ok())
        .is_some_and(|marked_at| is_fresh(marked_at, now_ms))
        .then_some(Restart::Manual)
}

/// 起動したときにウィンドウを出すか。
/// - 利用者の操作による更新のあと: 自動起動の引数が付いていても出す（更新できたことが分かるように）
/// - 自動の更新のあと: 引数が付いていなくても出さない（トレイに戻るだけにする）
/// - それ以外: Windows の起動時の自動起動（`--autostart`）なら出さず、トレイに常駐する
pub fn show_window_on_launch(autostart: bool, restart: Option<Restart>) -> bool {
    match restart {
        Some(Restart::Manual) => true,
        Some(Restart::Auto) => false,
        None => !autostart,
    }
}

/// 自動では入れないバージョン（前に自動でインストールして、更新できていなかった）。
pub fn auto_skip_version(db: &Database) -> Option<String> {
    db.get_value(AUTO_SKIP_KEY).ok().flatten()
}

/// 自動で更新したことの知らせ（更新後のバージョン）を取り出す。1 回で消す。
/// その後さらに別のバージョンになっていたら、知らせない。
fn take_notice(db: &Database, current_version: &str) -> Option<String> {
    let version = db.get_value(NOTICE_KEY).ok().flatten()?;
    let _ = db.delete_value(NOTICE_KEY);
    (version == current_version).then_some(version)
}

/// 更新してよい状態か。更新はアプリを終了させるので、録音中と AI の生成中は始めない。
async fn ensure_can_update(app: &AppHandle) -> Result<(), (UpdatePostponeReason, CommandError)> {
    if app.state::<RecorderState>().busy_note_id().await.is_some() {
        return Err((
            UpdatePostponeReason::Recording,
            CommandError(MSG_RECORDING.into()),
        ));
    }
    if app.state::<AiState>().is_busy() {
        return Err((
            UpdatePostponeReason::AiBusy,
            CommandError(MSG_AI_BUSY.into()),
        ));
    }
    Ok(())
}

/// 更新をダウンロードする。進み具合は画面へ知らせる。
/// ダウンロードが終わると、署名と記述を確かめる（合わなければエラー）。
pub(crate) async fn download(
    app: &AppHandle,
    update: &VerifiedUpdate,
) -> Result<Arc<Package>, UpdateError> {
    let (_, client) = source_and_client(app, Purpose::Download)?;
    let state = app.state::<UpdateState>();
    let package = update
        .download(&client, |chunk_bytes, total_bytes| {
            let progressed = state.lock().add_progress(chunk_bytes as u64, total_bytes);
            if let Some(status) = progressed {
                emit_status(app, &status);
            }
        })
        .await?;
    Ok(Arc::new(package))
}

async fn download_and_install(
    app: &AppHandle,
    update: &VerifiedUpdate,
    package: Option<Arc<Package>>,
) -> CmdResult<()> {
    let state = app.state::<UpdateState>();
    let package = match package {
        Some(package) => package,
        None => download(app, update).await.map_err(|err| {
            log_failure(app, UpdateFailureStage::Download, Some(false), &err);
            state.lock().record_failure();
            CommandError(install_error_message(&err))
        })?,
    };

    background::wait_for_settings(app).await;
    // ダウンロード中に会議を検出して録音が始まっていたら、その録音を止めない
    if let Err((reason, err)) = ensure_can_update(app).await {
        crate::debug::record(
            app,
            LogEvent::UpdateInstallPostponed {
                auto: false,
                reason,
            },
        );
        return Err(err);
    }

    let status = state.lock().begin_installing();
    emit_status(app, &status);
    crate::debug::record(
        app,
        LogEvent::UpdateInstalling {
            auto: false,
            from: app.package_info().version.to_string(),
            to: update.version().to_string(),
        },
    );
    mark_restart(&app.state::<AppState>().db(), now_ms());
    // `install` は、渡したファイルを記述と署名でもう一度確かめてからインストーラを起動する
    update.install(&package).map_err(|err| {
        handle_install_failure(app, Restart::Manual, &err);
        state.lock().record_failure();
        CommandError(install_error_message(&err))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateFailureStage {
    Check,
    Download,
    Install,
}

/// ダウンロード失敗の固定の文から、HTTP の状態コードだけを取る。
/// プラグインは `Download request failed with status: ` のあとに状態コードの表示（`404 Not Found`）を続ける。
fn download_http_status(message: &str) -> Option<u16> {
    const PREFIX: &str = "Download request failed with status: ";
    let rest = message.strip_prefix(PREFIX)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.len() != 3 {
        return None;
    }
    let after = &rest[digits.len()..];
    if !(after.is_empty() || after.starts_with(' ')) {
        return None;
    }
    let code = digits.parse::<u16>().ok()?;
    (100..=599).contains(&code).then_some(code)
}

/// 失敗を、ログ用の固定分類・ステータスコード・IO 分類・OS エラー番号にする。
fn classify_update_error(
    err: &UpdateError,
) -> (
    UpdateFailureKind,
    UpdateFailureCause,
    Option<u16>,
    Option<IoErrorKind>,
    Option<i32>,
) {
    match err {
        UpdateError::Updater(err) => classify_updater_error(err),
        UpdateError::Refused { refusal, .. } => (
            UpdateFailureKind::Signature,
            refusal_cause(*refusal),
            None,
            None,
            None,
        ),
        UpdateError::ManifestTooLarge => (
            UpdateFailureKind::Other,
            UpdateFailureCause::ResponseTooLarge,
            None,
            None,
            None,
        ),
    }
}

/// プラグインのエラーから、ログ用の固定分類・ステータスコード・IO 分類・OS エラー番号を取り出す。
/// 自由なエラー文は残さない。ダウンロード失敗の固定の接頭辞からは、状態コードの数字だけを取る。
pub(crate) fn classify_updater_error(
    err: &tauri_plugin_updater::Error,
) -> (
    UpdateFailureKind,
    UpdateFailureCause,
    Option<u16>,
    Option<IoErrorKind>,
    Option<i32>,
) {
    use tauri_plugin_updater::Error;
    let kind = match err {
        Error::Reqwest(_) | Error::Network(_) => UpdateFailureKind::Network,
        Error::Minisign(_)
        | Error::Base64(_)
        | Error::SignatureUtf8(_)
        | Error::SignedVersionMismatch { .. }
        | Error::MissingSignedVersion => UpdateFailureKind::Signature,
        Error::ReleaseNotFound => UpdateFailureKind::ReleaseNotFound,
        Error::TargetNotFound(_)
        | Error::TargetsNotFound(_)
        | Error::UnsupportedOs
        | Error::UnsupportedArch => UpdateFailureKind::UnsupportedTarget,
        _ => UpdateFailureKind::Other,
    };
    let (cause, status, io_kind, os_error) = match err {
        Error::Reqwest(req) => {
            let status = req.status().map(|s| s.as_u16());
            let cause = if req.is_timeout() {
                UpdateFailureCause::Timeout
            } else if req.is_connect() {
                UpdateFailureCause::Connect
            } else if status.is_some() {
                UpdateFailureCause::HttpStatus
            } else {
                UpdateFailureCause::Network
            };
            (cause, status, None, extract_os_error(req))
        }
        Error::Network(message) => match download_http_status(message) {
            Some(status) => (UpdateFailureCause::HttpStatus, Some(status), None, None),
            None => (UpdateFailureCause::Network, None, None, None),
        },
        Error::Minisign(_) => (UpdateFailureCause::Minisign, None, None, None),
        Error::Base64(_) => (UpdateFailureCause::Base64, None, None, None),
        Error::SignatureUtf8(_) => (UpdateFailureCause::SignatureUtf8, None, None, None),
        Error::SignedVersionMismatch { .. } => {
            (UpdateFailureCause::SignedVersionMismatch, None, None, None)
        }
        Error::MissingSignedVersion => (UpdateFailureCause::MissingSignedVersion, None, None, None),
        Error::ReleaseNotFound => (UpdateFailureCause::ReleaseNotFound, None, None, None),
        Error::TargetNotFound(_) | Error::TargetsNotFound(_) => {
            (UpdateFailureCause::TargetNotFound, None, None, None)
        }
        Error::UnsupportedOs => (UpdateFailureCause::UnsupportedOs, None, None, None),
        Error::UnsupportedArch => (UpdateFailureCause::UnsupportedArch, None, None, None),
        Error::Io(io_err) => (
            UpdateFailureCause::Io,
            None,
            Some(IoErrorKind::from_std(io_err.kind())),
            extract_os_error(io_err),
        ),
        Error::Semver(_) => (UpdateFailureCause::Semver, None, None, None),
        Error::Serialization(_) => (UpdateFailureCause::Serialization, None, None, None),
        Error::UrlParse(_) => (UpdateFailureCause::UrlParse, None, None, None),
        Error::EmptyEndpoints => (UpdateFailureCause::EmptyEndpoints, None, None, None),
        Error::FailedToDetermineExtractPath => (UpdateFailureCause::ExtractPath, None, None, None),
        Error::TempDirNotOnSameMountPoint => {
            (UpdateFailureCause::TempDirMountPoint, None, None, None)
        }
        Error::PreviousAppNotRestored(_) => {
            (UpdateFailureCause::PreviousAppNotRestored, None, None, None)
        }
        Error::BinaryNotFoundInArchive => (
            UpdateFailureCause::BinaryNotFoundInArchive,
            None,
            None,
            None,
        ),
        Error::TempDirNotFound => (UpdateFailureCause::TempDirNotFound, None, None, None),
        Error::AuthenticationFailed => (UpdateFailureCause::AuthenticationFailed, None, None, None),
        Error::DebInstallFailed => (UpdateFailureCause::DebInstallFailed, None, None, None),
        Error::PackageInstallFailed => (UpdateFailureCause::PackageInstallFailed, None, None, None),
        Error::InvalidUpdaterFormat => (UpdateFailureCause::InvalidUpdaterFormat, None, None, None),
        Error::Http(_) | Error::InvalidHeaderValue(_) | Error::InvalidHeaderName(_) => {
            (UpdateFailureCause::HttpHeader, None, None, None)
        }
        Error::FormatDate => (UpdateFailureCause::FormatDate, None, None, None),
        Error::InsecureTransportProtocol => {
            (UpdateFailureCause::InsecureTransport, None, None, None)
        }
        Error::Tauri(_) => (UpdateFailureCause::Tauri, None, None, None),
        _ => (UpdateFailureCause::Other, None, None, None),
    };
    (kind, cause, status, io_kind, os_error)
}

/// 更新の確認・ダウンロード・インストールの失敗を、構造化された分類・コードだけで書く。
/// `auto` は、自動の更新か（確認の失敗では `None`）。
pub(crate) fn log_failure(
    app: &AppHandle,
    stage: UpdateFailureStage,
    auto: Option<bool>,
    err: &UpdateError,
) {
    let current = app.package_info().version.to_string();
    let version = match err {
        UpdateError::Refused { version, .. } => Some(version.clone()),
        _ => None,
    };
    let (kind, cause, status, io_kind, os_error) = classify_update_error(err);
    let event = match stage {
        UpdateFailureStage::Check => LogEvent::UpdateCheckFailed {
            current,
            version,
            kind,
            cause,
            status,
            io_kind,
            os_error,
        },
        UpdateFailureStage::Download => LogEvent::UpdateDownloadFailed {
            current,
            version,
            auto: auto.unwrap_or(false),
            kind,
            cause,
            status,
            io_kind,
            os_error,
        },
        UpdateFailureStage::Install => LogEvent::UpdateInstallFailed {
            current,
            version,
            auto: auto.unwrap_or(false),
            kind,
            cause,
            status,
            io_kind,
            os_error,
        },
    };
    crate::debug::record(app, event);
}

#[tauri::command]
pub fn get_app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

#[tauri::command]
pub fn get_update_status(updates: State<'_, UpdateState>) -> UpdateStatus {
    updates.lock().status()
}

/// 自動で更新したあと、メインウィンドウを表示しているときに 1 回だけ、更新後のバージョンを返す
/// （ウィンドウを出さずに起動し直すので、次にウィンドウを開いたときに知らせる）。
#[tauri::command]
pub fn take_update_notice(app: AppHandle, state: State<'_, AppState>) -> Option<String> {
    if !background::main_window_visible(&app) {
        return None;
    }
    take_notice(&state.db(), &app.package_info().version.to_string())
}

/// 手動の確認。失敗したら理由を返す（自動確認と違い、黙って無視しない）。
#[tauri::command]
pub async fn check_for_update(app: AppHandle) -> CmdResult<UpdateStatus> {
    let outcome = check(&app)
        .await
        .map_err(|err| CommandError(check_error_message(&err)))?;
    // 設定がオンなら、見つけた更新のダウンロードをすぐ始める
    if outcome.recorded {
        app.state::<UpdateState>().wake.notify_one();
    }
    Ok(outcome.status)
}

/// 見つけてある更新をインストールする（まだならダウンロードしてから）。進み具合は `update-status` イベントで知らせる。
/// Windows ではインストーラを起動した時点でこのアプリが終了し、インストール後に起動し直される。
#[tauri::command]
pub async fn install_update(app: AppHandle) -> CmdResult<()> {
    ensure_can_update(&app).await.map_err(|(_, err)| err)?;
    let updates = app.state::<UpdateState>();
    let (update, package) = updates.lock().begin_install().map_err(CommandError)?;
    let _work = crate::lifecycle::track_work(&app, ActiveWorkKind::UpdateInstalling);
    emit_status(&app, &updates.lock().status());

    // 失敗は、段階ごとに download_and_install の中で書く
    if let Err(err) = download_and_install(&app, &update, package).await {
        let status = updates.lock().abort_install();
        emit_status(&app, &status);
        return Err(err);
    }
    // Windows ではここに来ない（インストーラの起動後にプロセスが終了する）。
    // それ以外の環境では、入れ替えたあと自分で起動し直す
    crate::lifecycle::set_exit_reason(&app, ExitReason::Update);
    app.restart()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テストの更新は、署名された記述を文字列で表す。配布物は、記述とバイト列の組。
    impl Candidate for &'static str {
        type Package = Arc<(&'static str, Vec<u8>)>;

        fn accepts(&self, package: &Self::Package) -> bool {
            package.0 == *self
        }
    }

    impl<U: Candidate> Tracker<U> {
        fn check_now(&mut self, found: Option<(AvailableUpdate, U)>, now_ms: i64) -> UpdateStatus {
            let id = self.begin_check(now_ms).unwrap();
            let outcome = self.record_check(id, found, now_ms);
            assert!(outcome.recorded);
            outcome.status
        }
    }

    #[test]
    fn update_notes_preserve_indentation_and_trim_blank_lines() {
        for notes in ["  - 更新\n  - 修正", "    code  "] {
            let body = format!(" \r\n{notes}\r\n\t");
            assert_eq!(update_notes(Some(&body)).as_deref(), Some(notes));
        }
        for body in [None, Some(""), Some(" \t\n　")] {
            assert_eq!(update_notes(body), None);
        }
    }

    fn available(version: &str) -> AvailableUpdate {
        AvailableUpdate {
            version: version.into(),
            notes: Some("- 変更点".into()),
            published_at: Some(1_700_000_000_000),
        }
    }

    fn found(version: &str) -> Option<(AvailableUpdate, &'static str)> {
        Some((available(version), "更新の本体"))
    }

    fn package() -> Arc<(&'static str, Vec<u8>)> {
        Arc::new(("更新の本体", vec![1, 2, 3]))
    }

    /// 自動更新がオンで、0.3.0 を見つけてダウンロードまで済ませた状態
    fn downloaded() -> Tracker<&'static str> {
        let mut tracker = Tracker::new(true, None);
        tracker.check_now(found("0.3.0"), 1_000);
        tracker
            .begin_background_download()
            .expect("ダウンロードを始める");
        tracker.finish_background_download(package());
        tracker
    }

    const HOUR: i64 = 60 * 60 * 1000;

    // [UPD-005]
    #[test]
    fn check_result_becomes_the_status() {
        let mut tracker = Tracker::<&str>::default();
        assert_eq!(tracker.status().available, None);
        assert_eq!(tracker.status().checked_at, None);

        let status = tracker.check_now(found("0.3.0"), 1_000);
        assert_eq!(status.available, Some(available("0.3.0")));
        assert_eq!(status.checked_at, Some(1_000));
        assert_eq!(status.phase, UpdatePhase::Idle);

        // その後の確認で見つからなければ（リリースが取り下げられた等）消す
        let status = tracker.check_now(None, 2_000);
        assert_eq!(status.available, None);
        assert_eq!(status.checked_at, Some(2_000));
        assert_eq!(tracker.begin_install(), Err(MSG_NO_UPDATE.to_string()));
    }

    // [UPD-032][UPD-058][UPD-039]
    #[test]
    fn older_check_cannot_clear_a_newly_found_update() {
        let mut tracker = Tracker::default();
        let older = tracker.begin_check(1_000).unwrap();
        let newer = tracker.begin_check(2_000).unwrap();
        let current = tracker.record_check(newer, found("0.3.0"), 3_000);
        let ignored = tracker.record_check(older, None, 4_000);
        assert_eq!(tracker.status().available, Some(available("0.3.0")));
        assert!(current.recorded);
        assert!(!ignored.recorded);
        assert_eq!(ignored.status, current.status);
        assert_eq!(tracker.status(), current.status);
        assert_eq!(tracker.last_attempt_ms, Some(2_000));
        assert!(tracker.last_attempt_ok);
        assert!(!tracker.check_due(2_000 + 6 * HOUR - 1));
        assert!(tracker.check_due(2_000 + 6 * HOUR));
    }

    // [UPD-032]
    #[test]
    fn later_check_replaces_an_earlier_result() {
        let mut tracker = Tracker::default();
        let older = tracker.begin_check(1_000).unwrap();
        let newer = tracker.begin_check(1_000).unwrap();
        let first = tracker.record_check(older, found("0.3.0"), 2_000);
        assert!(first.recorded);
        let second = tracker.record_check(newer, None, 3_000);
        assert!(second.recorded);
        assert!(second.status.revision > first.status.revision);
        assert_eq!(tracker.status().available, None);
        assert_eq!(tracker.status().checked_at, Some(3_000));
    }

    // [UPD-032][UPD-039]
    #[test]
    fn retries_after_a_later_check_fails_despite_an_earlier_success() {
        let mut tracker = Tracker::<&str>::default();
        let older = tracker.begin_check(1_000).unwrap();
        tracker.begin_check(2_000).unwrap();
        assert!(tracker.record_check(older, None, 3_000).recorded);

        // 後の確認が応答を待つ間は、自動確認を始めない。
        assert!(!tracker.check_due(2_000 + CHECK_TIMEOUT.as_millis() as i64));
        // 後の確認はタイムアウトし、結果を記録しない。
        assert!(!tracker.check_due(2_000 + RETRY_INTERVAL_MS - 1));
        assert!(tracker.check_due(2_000 + RETRY_INTERVAL_MS));
    }

    // [UPD-032][UPD-039]
    #[test]
    fn failed_later_check_does_not_block_an_earlier_result() {
        let mut tracker = Tracker::default();
        let older = tracker.begin_check(1_000).unwrap();
        // 後から始めた確認は通信に失敗し、結果を記録しない。
        tracker.begin_check(2_000).unwrap();
        let outcome = tracker.record_check(older, found("0.3.0"), 3_000);
        assert!(outcome.recorded);
        assert_eq!(tracker.status().available, Some(available("0.3.0")));
        assert_eq!(tracker.status().checked_at, Some(3_000));
        assert!(!tracker.check_due(2_000 + RETRY_INTERVAL_MS - 1));
        assert!(tracker.check_due(2_000 + RETRY_INTERVAL_MS));
    }

    // [UPD-058]
    #[test]
    fn ignored_check_returns_the_current_downloaded_status() {
        let mut tracker = Tracker::new(true, None);
        let older = tracker.begin_check(1_000).unwrap();
        tracker.check_now(found("0.3.0"), 2_000);
        tracker.begin_background_download().unwrap();
        let ready = tracker.finish_background_download(package());
        let ignored = tracker.record_check(older, None, 3_000);
        assert!(!ignored.recorded);
        assert_eq!(ignored.status, ready);
        assert_eq!(tracker.status(), ready);
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", Some(package()))));
    }

    // [UPD-058][UPD-039][UPD-049]
    #[test]
    fn ignored_check_preserves_retry_delays_after_failures() {
        let mut tracker = Tracker::new(true, None);
        let older = tracker.begin_check(1_000).unwrap();
        tracker.check_now(found("0.3.0"), 2_000);
        tracker.begin_background_download().unwrap();
        let failed = tracker.fail_auto();
        // 直近の確認も失敗し、30 分後に再確認する。
        tracker.begin_check(3_000).unwrap();
        let ignored = tracker.record_check(older, found("0.3.1"), 4_000);
        assert!(!ignored.recorded);
        assert_eq!(ignored.status, failed);
        assert!(!tracker.check_due(3_000 + RETRY_INTERVAL_MS - 1));
        assert!(tracker.check_due(3_000 + RETRY_INTERVAL_MS));
        assert!(tracker.auto_failed());
        assert_eq!(tracker.begin_background_download(), None);
    }

    // [UPD-020]
    #[test]
    fn with_auto_update_off_nothing_is_downloaded_or_installed_automatically() {
        let mut tracker = Tracker::<&str>::default();
        let status = tracker.check_now(found("0.3.0"), 1_000);
        assert!(!status.ready);
        assert_eq!(tracker.begin_background_download(), None);
        assert!(!tracker.auto_update());
        assert!(!tracker.downloaded());
        assert_eq!(tracker.begin_auto_install(), None);
        assert_eq!(tracker.status().phase, UpdatePhase::Idle);
        // 利用者の操作では、これまでどおりダウンロードから始める
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", None)));
        assert_eq!(tracker.status().phase, UpdatePhase::Downloading);
    }

    // [UPD-021]
    #[test]
    fn with_auto_update_on_a_found_update_is_downloaded_and_kept_until_it_can_be_installed() {
        let mut tracker = Tracker::<&str>::new(true, None);
        assert_eq!(
            tracker.begin_background_download(),
            None,
            "更新が見つかっていなければ何もしない"
        );

        tracker.check_now(found("0.3.0"), 1_000);
        assert!(tracker.auto_update());
        assert!(
            !tracker.downloaded(),
            "ダウンロードが済むまではインストールしない"
        );
        assert_eq!(tracker.begin_auto_install(), None);

        assert_eq!(tracker.begin_background_download(), Some("更新の本体"));
        assert_eq!(tracker.status().phase, UpdatePhase::Downloading);
        assert_eq!(
            tracker.begin_background_download(),
            None,
            "同時に 2 つはダウンロードしない"
        );
        assert_eq!(tracker.begin_install(), Err(MSG_IN_PROGRESS.to_string()));
        assert!(
            tracker.add_progress(500, Some(1_000)).is_some(),
            "進み具合は手動のときと同じに知らせる"
        );

        let status = tracker.finish_background_download(package());
        assert_eq!(status.phase, UpdatePhase::Idle);
        assert!(status.ready);
        assert_eq!((status.downloaded_bytes, status.total_bytes), (0, None));
        assert!(tracker.downloaded());
        assert_eq!(
            tracker.begin_background_download(),
            None,
            "ダウンロード済みなら繰り返さない"
        );

        assert_eq!(
            tracker.begin_auto_install(),
            Some(("更新の本体", package()))
        );
        assert_eq!(tracker.status().phase, UpdatePhase::Installing);
        assert_eq!(tracker.begin_auto_install(), None);
    }

    // [UPD-053]
    #[test]
    fn manual_install_uses_the_downloaded_package() {
        let mut tracker = downloaded();
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", Some(package()))));
        assert_eq!(
            tracker.status().phase,
            UpdatePhase::Installing,
            "ダウンロードは飛ばす"
        );

        // 録音が始まっていた等で中止しても、ファイルは持ったまま次の機会を待つ
        let status = tracker.abort_install();
        assert!(status.ready);
        assert!(tracker.downloaded());

        // インストールできなかったファイルは捨てて、次はダウンロードからやり直す
        tracker.begin_install().unwrap();
        tracker.record_failure();
        assert!(!tracker.abort_install().ready);
        assert_eq!(
            tracker.begin_background_download(),
            None,
            "失敗後の定期処理では再取得しない"
        );
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", None)));
    }

    // [UPD-055]
    #[test]
    fn turning_auto_update_off_stops_the_pending_install_without_a_restart() {
        let mut tracker = downloaded();
        assert_eq!(
            tracker.set_auto_update(true),
            None,
            "変わらなければ何もしない"
        );

        let status = tracker.set_auto_update(false).expect("オフにした");
        assert!(!status.ready);
        assert_eq!(
            status.available,
            Some(available("0.3.0")),
            "更新があることは知らせ続ける"
        );
        assert!(!tracker.auto_update());
        assert!(!tracker.downloaded());
        assert_eq!(tracker.begin_auto_install(), None);
        assert_eq!(tracker.begin_background_download(), None);

        // オンに戻すと、ダウンロードからやり直す
        assert!(tracker.set_auto_update(true).is_some());
        assert_eq!(tracker.begin_background_download(), Some("更新の本体"));

        // ダウンロード中にオフにしたら、終わってもファイルを持たない
        tracker.set_auto_update(false);
        let status = tracker.finish_background_download(package());
        assert_eq!(status.phase, UpdatePhase::Idle);
        assert!(!status.ready);
        assert_eq!(tracker.begin_auto_install(), None);
    }

    // [UPD-049][UPD-027][UPD-056]
    #[test]
    fn a_failed_automatic_attempt_waits_for_the_next_check() {
        let mut tracker = Tracker::<&str>::new(true, None);
        tracker.check_now(found("0.3.0"), 1_000);
        tracker.begin_background_download().unwrap();
        let status = tracker.fail_auto();
        assert_eq!(status.phase, UpdatePhase::Idle);
        assert!(!status.ready);
        assert_eq!(status.available, Some(available("0.3.0")));
        assert_eq!(
            tracker.begin_background_download(),
            None,
            "すぐには繰り返さない"
        );
        // 利用者の操作では試せる
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", None)));
        tracker.abort_install();

        // 次に確認できたら、もう一度ダウンロードする
        tracker.check_now(found("0.3.0"), 2_000);
        assert_eq!(tracker.begin_background_download(), Some("更新の本体"));
        tracker.finish_background_download(package());

        // インストールに失敗したときも同じ（ファイルを捨てて、次の確認を待つ）
        tracker.begin_auto_install().unwrap();
        assert!(!tracker.fail_auto().ready);
        assert_eq!(tracker.begin_background_download(), None);
        assert_eq!(tracker.begin_auto_install(), None);
        assert_eq!(
            tracker.begin_install(),
            Ok(("更新の本体", None)),
            "利用者の操作では試せる"
        );
    }

    // [UPD-021]
    #[test]
    fn downloaded_package_is_kept_only_for_the_same_version() {
        let mut tracker = downloaded();
        assert!(
            tracker.check_now(found("0.3.0"), 2_000).ready,
            "同じバージョンなら持ったまま"
        );

        let status = tracker.check_now(found("0.3.1"), 3_000);
        assert!(
            !status.ready,
            "別のバージョンが出たら、前のファイルは使わない"
        );
        assert_eq!(tracker.begin_auto_install(), None);
        assert_eq!(tracker.begin_background_download(), Some("更新の本体"));
        tracker.finish_background_download(package());

        // リリースが取り下げられたら捨てる
        assert!(!tracker.check_now(None, 4_000).ready);
        assert_eq!(tracker.begin_auto_install(), None);
    }

    // [UPD-036]
    #[test]
    fn downloaded_package_is_kept_only_for_the_same_statement() {
        let mut tracker = downloaded();
        let replaced = Some((available("0.3.0"), "差し替えた本体"));
        let status = tracker.check_now(replaced, 2_000);
        assert!(!status.ready, "同じバージョンでも、記述が違えば使わない");
        assert_eq!(tracker.begin_auto_install(), None);
        assert_eq!(tracker.begin_background_download(), Some("差し替えた本体"));
    }

    // [UPD-037][UPD-039]
    #[test]
    fn the_self_check_result_does_not_change_the_status_or_the_next_check() {
        for self_check in [None, Some(Ok(())), Some(Err(Refusal::Signature))] {
            let checked = Checked::<&'static str>::UpToDate { self_check };
            let (found, event) = checked.into_parts("0.5.18");
            assert_eq!(event.is_some(), self_check.is_some(), "記録する");
            let mut tracker = Tracker::<&str>::default();
            let found = found.map(|update| (available("0.3.0"), update));
            let status = tracker.check_now(found, 1_000);
            assert_eq!(
                (status.available, status.checked_at, status.revision),
                (None, Some(1_000), 1)
            );
            assert!(!tracker.check_due(1_000 + 6 * HOUR - 1));
            assert!(tracker.check_due(1_000 + 6 * HOUR));
        }
    }

    // [UPD-038]
    #[test]
    fn the_embedded_public_key_is_readable() {
        let UpdateTrust(policy) = UpdateTrust::product();
        assert_eq!(policy.public_keys.len(), 1);
        assert_eq!(policy.public_keys[0].len(), update_trust::PUBLIC_KEY_BYTES);
        assert_eq!(
            (policy.product, policy.os, policy.arch, policy.kind),
            ("kiroscribe", "windows", "x86_64", "nsis")
        );
        assert_eq!(policy.max_size, 200 * 1024 * 1024);
    }

    // [UPD-033]
    #[test]
    fn a_package_url_other_than_https_is_refused_unless_allowed() {
        let url = |url: &str| Url::parse(url).unwrap();
        assert!(require_https(&url("https://example.com/a.exe"), true).is_ok());
        assert!(require_https(&url("http://example.com/a.exe"), false).is_ok());
        for bad in ["http://example.com/a.exe", "file:///a.exe"] {
            assert!(require_https(&url(bad), true).is_err(), "{bad}");
        }
    }

    // [UPD-034][UPD-035][LOG-020]
    #[test]
    fn refusals_are_explained_and_classified() {
        for (refusal, message, cause) in [
            (
                Refusal::Envelope,
                "追加の署名がないか、形式が正しくありません",
                UpdateFailureCause::Envelope,
            ),
            (
                Refusal::Signature,
                "追加の署名を確認できませんでした",
                UpdateFailureCause::Signature,
            ),
            (
                Refusal::Format,
                "更新情報の形式に対応していません。手動で更新してください",
                UpdateFailureCause::Format,
            ),
            (
                Refusal::Product,
                "別のアプリか別の環境向けの更新のため、中止しました",
                UpdateFailureCause::Product,
            ),
            (
                Refusal::Channel,
                "別のアプリか別の環境向けの更新のため、中止しました",
                UpdateFailureCause::Channel,
            ),
            (
                Refusal::Target,
                "別のアプリか別の環境向けの更新のため、中止しました",
                UpdateFailureCause::Target,
            ),
            (
                Refusal::VersionMismatch,
                "署名された内容と更新情報の版が一致しません",
                UpdateFailureCause::VersionMismatch,
            ),
            (
                Refusal::NotNewer,
                "今の版より新しくない更新のため、中止しました",
                UpdateFailureCause::NotNewer,
            ),
            (
                Refusal::Size,
                "更新ファイルが大きすぎるため、中止しました",
                UpdateFailureCause::Size,
            ),
            (
                Refusal::Artifact,
                "取得したファイルが、署名された内容と一致しません",
                UpdateFailureCause::Artifact,
            ),
        ] {
            let err = UpdateError::Refused {
                refusal,
                version: "0.6.0".into(),
            };
            assert_eq!(check_error_message(&err), message);
            assert_eq!(install_error_message(&err), message);
            let (kind, classified, status, io_kind, os_error) = classify_update_error(&err);
            assert_eq!(
                (kind, classified),
                (UpdateFailureKind::Signature, cause),
                "{refusal:?}"
            );
            assert_eq!((status, io_kind, os_error), (None, None, None));
        }
    }

    // [UPD-028]
    #[test]
    fn a_version_that_failed_to_install_automatically_is_left_to_the_user() {
        let mut tracker = Tracker::<&str>::new(true, Some("0.3.0".into()));
        tracker.check_now(found("0.3.0"), 1_000);
        assert_eq!(tracker.begin_background_download(), None);
        assert_eq!(
            tracker.begin_install(),
            Ok(("更新の本体", None)),
            "知らせと手動の更新はそのまま"
        );
        tracker.abort_install();

        // その次のバージョンは、また自動で入れる
        tracker.check_now(found("0.3.1"), 2_000);
        assert_eq!(tracker.begin_background_download(), Some("更新の本体"));
    }

    // [UPD-022]
    #[test]
    fn waits_one_minute_before_checking_the_conditions_again() {
        assert_eq!(POLL_INTERVAL, Duration::from_secs(60));
    }

    // [UPD-022]
    #[test]
    fn installs_automatically_only_when_nothing_is_in_use() {
        let quiet = AutoInstallInput {
            has_update: true,
            auto_update: true,
            version_skipped: false,
            auto_failed: false,
            downloading: false,
            downloaded: true,
            recording: false,
            ai_busy: false,
            window_visible: Some(false),
            popup_open: false,
        };
        assert!(
            quiet.decide().install,
            "設定がオンで、ダウンロード済みで、トレイに隠れていて、何もしていない"
        );

        assert!(
            !AutoInstallInput {
                auto_update: false,
                ..quiet
            }
            .decide()
            .install,
            "設定がオフ"
        );
        assert!(
            !AutoInstallInput {
                downloaded: false,
                ..quiet
            }
            .decide()
            .install,
            "ダウンロードがまだ"
        );
        assert!(
            !AutoInstallInput {
                recording: true,
                ..quiet
            }
            .decide()
            .install,
            "録音中"
        );
        assert!(
            !AutoInstallInput {
                ai_busy: true,
                ..quiet
            }
            .decide()
            .install,
            "AI の生成中"
        );
        assert!(
            !AutoInstallInput {
                window_visible: Some(true),
                ..quiet
            }
            .decide()
            .install,
            "ウィンドウを表示中"
        );
        assert!(
            !AutoInstallInput {
                popup_open: true,
                ..quiet
            }
            .decide()
            .install,
            "ポップアップを表示中"
        );

        // 組み合わせをすべて確かめる: 1 つでも当てはまれば待つ
        for bits in 0..64_u8 {
            let flag = |bit: u8| bits & (1 << bit) != 0;
            let input = AutoInstallInput {
                auto_update: flag(0),
                downloaded: flag(1),
                recording: flag(2),
                ai_busy: flag(3),
                window_visible: Some(flag(4)),
                popup_open: flag(5),
                ..quiet
            };
            assert_eq!(input.decide().install, input == quiet, "{input:?}");
        }
    }

    // [UPD-050][UPD-051][LOG-023][LOG-024]
    #[test]
    fn an_automatic_install_is_skipped_with_a_reason_that_the_log_can_show() {
        let ready = AutoInstallInput {
            has_update: true,
            auto_update: true,
            version_skipped: false,
            auto_failed: false,
            downloading: false,
            downloaded: true,
            recording: false,
            ai_busy: false,
            window_visible: Some(false),
            popup_open: false,
        };
        assert_eq!(ready.decide().reason, "ready");
        assert!(ready.decide().install);
        assert!(ready.decide().report);

        let cases = [
            (
                AutoInstallInput {
                    auto_update: false,
                    ..ready
                },
                "autoOff",
            ),
            (
                AutoInstallInput {
                    version_skipped: true,
                    ..ready
                },
                "versionSkipped",
            ),
            (
                AutoInstallInput {
                    auto_failed: true,
                    ..ready
                },
                "waitingAfterFailure",
            ),
            (
                AutoInstallInput {
                    downloading: true,
                    downloaded: false,
                    ..ready
                },
                "downloading",
            ),
            (
                AutoInstallInput {
                    downloaded: false,
                    ..ready
                },
                "notDownloaded",
            ),
            (
                AutoInstallInput {
                    recording: true,
                    ..ready
                },
                "recording",
            ),
            (
                AutoInstallInput {
                    ai_busy: true,
                    ..ready
                },
                "aiBusy",
            ),
            (
                AutoInstallInput {
                    window_visible: None,
                    ..ready
                },
                "windowUnknown",
            ),
            (
                AutoInstallInput {
                    window_visible: Some(true),
                    ..ready
                },
                "windowVisible",
            ),
            (
                AutoInstallInput {
                    popup_open: true,
                    ..ready
                },
                "popupOpen",
            ),
        ];
        for (input, reason) in cases {
            let decision = input.decide();
            assert!(!decision.install, "{reason}");
            assert_eq!(decision.reason, reason);
            assert!(decision.report, "{reason}");
        }

        // 録音中かつウィンドウを表示中なら、先に録音中と分かる
        let both = AutoInstallInput {
            recording: true,
            window_visible: Some(true),
            ..ready
        };
        assert_eq!(both.decide().reason, "recording");

        // 新しい版が無いあいだは、ログに書かない
        let idle = AutoInstallInput {
            has_update: false,
            downloaded: false,
            ..ready
        };
        assert!(!idle.decide().report);
        assert!(!idle.decide().install);

        // 判定できないウィンドウは、閉じて見えても入れない
        assert!(
            !AutoInstallInput {
                window_visible: None,
                ..ready
            }
            .decide()
            .install
        );
    }

    // [UPD-022]
    #[test]
    fn a_download_or_install_in_progress_is_not_ready_to_install() {
        let mut tracker = Tracker::<&str>::new(true, None);
        tracker.check_now(found("0.3.0"), 1_000);
        tracker.begin_background_download().unwrap();
        assert!(!tracker.downloaded(), "ダウンロード中");
        tracker.finish_background_download(package());
        assert!(tracker.downloaded());

        // 手動のインストールと重ねない
        tracker.begin_install().unwrap();
        assert!(!tracker.downloaded());
        assert_eq!(tracker.begin_auto_install(), None);
    }

    // [UPD-001][UPD-039][UPD-041]
    #[test]
    fn checks_every_six_hours_and_retries_sooner_after_a_failure() {
        let mut tracker = Tracker::<&str>::default();
        assert!(tracker.check_due(0), "起動後の最初の確認");

        // 失敗した確認（begin_check だけで結果が記録されない）のあとは 30 分後に試す
        assert!(tracker.begin_check(0).is_some());
        assert!(
            !tracker.check_due(20_000),
            "手動確認後は起動の 20 秒後に再確認しない"
        );
        assert!(!tracker.check_due(29 * 60 * 1000));
        assert!(tracker.check_due(30 * 60 * 1000));

        // 成功したら 6 時間後
        tracker.check_now(None, HOUR);
        assert!(!tracker.check_due(HOUR + 6 * HOUR - 1));
        assert!(tracker.check_due(HOUR + 6 * HOUR));
        assert!(tracker.check_due(0), "時計が戻されても確認が止まらない");
    }

    // [UPD-040][UPD-014][UPD-015][UPD-057]
    #[test]
    fn install_needs_a_found_update_and_runs_one_at_a_time() {
        let mut tracker = Tracker::<&str>::default();
        assert_eq!(tracker.begin_install(), Err(MSG_NO_UPDATE.to_string()));

        tracker.check_now(found("0.3.0"), 1_000);
        let pending = tracker.begin_check(1_500).unwrap();
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", None)));
        assert_eq!(tracker.status().phase, UpdatePhase::Downloading);
        assert_eq!(tracker.begin_install(), Err(MSG_IN_PROGRESS.to_string()));

        // インストール中は確認しない。途中で届いた確認の結果で、ダウンロード中の更新を差し替えない
        assert!(!tracker.check_due(100 * HOUR));
        assert!(tracker.begin_check(100 * HOUR).is_none());
        let status = tracker.record_check(pending, None, 2_000).status;
        assert_eq!(status.available, Some(available("0.3.0")));
        assert_eq!(status.checked_at, Some(1_000));

        // 失敗して中止したら、同じ更新をもう一度試せる
        let status = tracker.abort_install();
        assert_eq!(status.phase, UpdatePhase::Idle);
        assert_eq!(status.available, Some(available("0.3.0")));

        // 更新中に終わった確認の結果は使わず、その開始から 30 分後に再確認する。
        assert!(!tracker.check_due(1_500 + RETRY_INTERVAL_MS - 1));
        assert!(tracker.check_due(1_500 + RETRY_INTERVAL_MS));
        assert_eq!(tracker.begin_install(), Ok(("更新の本体", None)));
    }

    // [UPD-009]
    #[test]
    fn download_progress_is_reported_once_per_percent() {
        let mut tracker = Tracker::<&str>::default();
        tracker.check_now(found("0.3.0"), 1_000);
        assert_eq!(
            tracker.add_progress(10, Some(1_000)),
            None,
            "ダウンロード中でなければ数えない"
        );
        tracker.begin_install().unwrap();

        let total = Some(10_000);
        assert_eq!(tracker.add_progress(50, total), None, "1% に満たない");
        let status = tracker.add_progress(50, total).expect("1% に達した");
        assert_eq!((status.downloaded_bytes, status.total_bytes), (100, total));
        assert_eq!(tracker.add_progress(99, total), None);
        assert!(tracker.add_progress(1, total).is_some());

        let mut reports = 0;
        for _ in 0..98 {
            if tracker.add_progress(100, total).is_some() {
                reports += 1;
            }
        }
        assert_eq!(reports, 98);
        assert_eq!(tracker.status().downloaded_bytes, 10_000);

        let status = tracker.begin_installing();
        assert_eq!(status.phase, UpdatePhase::Installing);
        assert_eq!(tracker.add_progress(100, total), None);

        // 中止すると進み具合は 0 に戻る
        let status = tracker.abort_install();
        assert_eq!((status.downloaded_bytes, status.total_bytes), (0, None));
    }

    // [UPD-009]
    #[test]
    fn progress_without_total_size_is_reported_by_bytes() {
        let mut tracker = Tracker::<&str>::default();
        tracker.check_now(found("0.3.0"), 1_000);
        tracker.begin_install().unwrap();
        assert_eq!(tracker.add_progress(PROGRESS_STEP_BYTES - 1, None), None);
        let status = tracker
            .add_progress(1, Some(0))
            .expect("512KB ごとに知らせる");
        assert_eq!(status.total_bytes, None, "大きさ 0 は不明として扱う");
    }

    // [UPD-031]
    #[test]
    fn revisions_follow_changes_even_between_progress_events() {
        let mut tracker = Tracker::<&str>::default();
        assert_eq!(tracker.status().revision, 0);
        let found = tracker.check_now(found("0.3.0"), 1_000);
        assert!(found.revision > 0);
        let pending = tracker.begin_check(1_500).unwrap();
        tracker.begin_install().unwrap();
        let started = tracker.status();
        assert!(started.revision > found.revision);
        assert_eq!(tracker.add_progress(1, Some(1_000)), None);
        let progress = tracker.status();
        assert!(progress.revision > started.revision);
        assert_eq!(tracker.record_check(pending, None, 2_000).status, progress);
        let installing = tracker.begin_installing();
        assert!(installing.revision > progress.revision);
        let failed = tracker.abort_install();
        assert!(failed.revision > installing.revision);
        assert_eq!(tracker.status(), failed);
    }

    // [UPD-031]
    #[test]
    fn automatic_updates_advance_the_same_revision() {
        let mut tracker = Tracker::new(true, None);
        let checked = tracker.check_now(found("0.3.0"), 1_000);
        tracker.begin_background_download().unwrap();
        let downloading = tracker.status();
        assert!(downloading.revision > checked.revision);
        let ready = tracker.finish_background_download(package());
        assert!(ready.revision > downloading.revision);
        let disabled = tracker.set_auto_update(false).unwrap();
        assert!(disabled.revision > ready.revision);

        let mut tracker = downloaded();
        let ready = tracker.status();
        tracker.begin_auto_install().unwrap();
        let installing = tracker.status();
        assert!(installing.revision > ready.revision);
        assert!(tracker.fail_auto().revision > installing.revision);
    }

    // [IPC-003][IPC-008]
    #[test]
    fn status_is_serialized_for_the_frontend() {
        let mut tracker = Tracker::<&str>::default();
        tracker.check_now(found("0.3.0"), 1_000);
        tracker.begin_install().unwrap();
        tracker.add_progress(500, Some(1_000));
        assert_eq!(
            serde_json::to_value(tracker.status()).unwrap(),
            serde_json::json!({
                "revision": 3,
                "available": {"version": "0.3.0", "notes": "- 変更点", "publishedAt": 1_700_000_000_000_i64},
                "checkedAt": 1_000,
                "phase": "downloading",
                "downloadedBytes": 500,
                "totalBytes": 1_000,
                "ready": false,
            })
        );
        assert_eq!(
            serde_json::to_value(downloaded().status()).unwrap()["ready"],
            true
        );
    }

    // [UPD-042][UPD-010][UPD-015]
    #[test]
    fn check_errors_are_explained_in_japanese() {
        use tauri_plugin_updater::Error;
        let check = |err: Error| check_error_message(&err.into());
        let install = |err: Error| install_error_message(&err.into());
        assert!(check(Error::ReleaseNotFound).contains("まだリリースが公開されていない"));
        for err in [
            Error::TargetNotFound("linux-x86_64".into()),
            Error::TargetsNotFound(vec!["windows-x86_64-nsis".into(), "windows-x86_64".into()]),
            Error::UnsupportedOs,
        ] {
            assert_eq!(
                check(err),
                "このパソコンの環境向けの更新は配布されていません"
            );
        }
        assert!(check(Error::Network("timeout".into())).contains("インターネット接続"));
        assert!(check(Error::EmptyEndpoints).starts_with("更新を確認できませんでした: "));
        assert_eq!(
            check_error_message(&UpdateError::ManifestTooLarge),
            "更新を確認できませんでした: 更新の情報が大きすぎます"
        );

        assert!(install(Error::MissingSignedVersion).contains("署名を確認できなかった"));
        assert!(install(Error::Network("503".into())).contains("ダウンロードできませんでした"));
        assert!(install(Error::InvalidUpdaterFormat)
            .starts_with("更新をインストールできませんでした: "));
    }

    // [UPD-013][UPD-054]
    #[test]
    fn manual_restart_marker_is_used_once_and_expires() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(
            take_restart(&db, "0.3.0", 1_000),
            None,
            "印がなければ通常の起動"
        );

        mark_restart(&db, 1_000);
        assert_eq!(
            take_restart(&db, "0.3.0", 31_000),
            Some(Restart::Manual),
            "更新の直後の起動"
        );
        assert_eq!(
            take_restart(&db, "0.3.0", 32_000),
            None,
            "2 回目の起動では使わない"
        );

        // インストールが途中で止まった等で残った古い印は無視して消す
        mark_restart(&db, 1_000);
        assert_eq!(
            take_restart(&db, "0.3.0", 1_000 + RESTART_MARKER_TTL_MS + 1),
            None
        );
        assert_eq!(db.get_value(RESTART_MARKER_KEY).unwrap(), None);

        mark_restart(&db, 5_000);
        clear_restart_markers(&db);
        assert_eq!(take_restart(&db, "0.3.0", 6_000), None);

        // 手動の更新では、知らせも「自動では入れない」記録も残さない
        assert_eq!(take_notice(&db, "0.3.0"), None);
        assert_eq!(auto_skip_version(&db), None);
    }

    // [UPD-024]
    #[test]
    fn automatic_restart_is_told_apart_from_a_manual_one() {
        let db = Database::open_in_memory().unwrap();
        mark_auto_restart(&db, "0.3.0", "0.4.0", 1_000);
        assert_eq!(take_restart(&db, "0.4.0", 31_000), Some(Restart::Auto));
        assert_eq!(
            take_restart(&db, "0.4.0", 32_000),
            None,
            "2 回目の起動では使わない"
        );
        assert_eq!(auto_skip_version(&db), None);

        // 印は、あとから付けた方だけが残る
        mark_restart(&db, 1_000);
        mark_auto_restart(&db, "0.3.0", "0.4.0", 2_000);
        assert_eq!(db.get_value(RESTART_MARKER_KEY).unwrap(), None);
        assert_eq!(take_restart(&db, "0.4.0", 3_000), Some(Restart::Auto));

        mark_auto_restart(&db, "0.3.0", "0.4.0", 1_000);
        mark_restart(&db, 2_000);
        assert_eq!(db.get_value(AUTO_RESTART_MARKER_KEY).unwrap(), None);
        assert_eq!(take_restart(&db, "0.4.0", 3_000), Some(Restart::Manual));
    }

    // [UPD-030][LOG-015][UPD-044]
    #[test]
    fn failed_installer_launch_preserves_resources_and_clears_restart_markers() {
        use crate::lifecycle::{self, LifecycleState};
        use kiroscribe_core::debug_log::DebugLog;
        use kiroscribe_core::secrets::MemorySecretStore;
        use tauri::Listener;

        struct TestResource;
        impl tauri::Resource for TestResource {}

        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_app();
        app.manage(DebugLog::open(dir.path()).unwrap());
        app.manage(LifecycleState::default());
        app.manage(AppState::new(
            Database::open_in_memory().unwrap(),
            Box::new(MemorySecretStore::default()),
        ));
        let window =
            tauri::WebviewWindowBuilder::new(&app, background::MAIN_LABEL, Default::default())
                .build()
                .unwrap();
        let native_window = window.as_ref().window();
        let app_resource = app.resources_table().add(TestResource);
        let window_resource = native_window.resources_table().add(TestResource);
        let webview_resource = window.resources_table().add(TestResource);
        let (shown, main_shown) = std::sync::mpsc::channel();
        app.listen_any(background::EVENT_MAIN_SHOWN, move |_| {
            let _ = shown.send(());
        });
        let error = UpdateError::Updater(tauri_plugin_updater::Error::Io(
            std::io::ErrorKind::PermissionDenied.into(),
        ));
        let state = app.state::<AppState>();
        let log = app.state::<DebugLog>();
        crate::log_started(app.handle(), false);
        lifecycle::on_startup_db_opened(app.handle(), &state.db(), None, false, now_ms(), None);
        let running = lifecycle::load_run_state(&state.db()).unwrap();

        for restart in [Restart::Auto, Restart::Manual] {
            match restart {
                Restart::Auto => mark_auto_restart(&state.db(), "0.3.0", "0.4.0", 1_000),
                Restart::Manual => mark_restart(&state.db(), 1_000),
            }
            prepare_installer_launch(app.handle());
            let clean = lifecycle::load_run_state(&state.db()).unwrap();
            assert!(clean.clean_exit);
            assert_eq!(clean.exit_reason, Some(ExitReason::Update));
            let summary = log.inspect_previous_session().unwrap();
            assert!(summary.ended_with_exit);
            assert_eq!(summary.last_event.as_deref(), Some("app.exit"));
            let text = std::fs::read_to_string(log.files().last().unwrap()).unwrap();
            let exit: serde_json::Value =
                serde_json::from_str(text.lines().last().unwrap()).unwrap();
            assert_eq!(exit["fields"]["reason"], "update");

            handle_install_failure(app.handle(), restart, &error);

            let db = state.db();
            assert_eq!(db.get_value(RESTART_MARKER_KEY).unwrap(), None);
            assert_eq!(db.get_value(AUTO_RESTART_MARKER_KEY).unwrap(), None);
            assert_eq!(lifecycle::load_run_state(&db).as_ref(), Some(&running));
            let summary = log.inspect_previous_session().unwrap();
            assert!(!summary.ended_with_exit);
            assert_eq!(summary.last_event.as_deref(), Some("update.install_failed"));
            assert!(app.resources_table().has(app_resource));
            assert!(native_window.resources_table().has(window_resource));
            assert!(window.resources_table().has(webview_resource));
            assert_eq!(
                main_shown.try_recv().is_ok(),
                cfg!(windows) && restart == Restart::Manual,
            );
        }
    }

    // [UPD-013][UPD-024]
    #[test]
    fn window_is_shown_on_launch_unless_started_in_the_background() {
        // 通常の起動: 自動起動（--autostart）のときだけ出さない
        assert!(show_window_on_launch(false, None));
        assert!(!show_window_on_launch(true, None));
        // 手動の更新のあと: 自動起動の引数が付いていても出す
        assert!(show_window_on_launch(true, Some(Restart::Manual)));
        assert!(show_window_on_launch(false, Some(Restart::Manual)));
        // 自動の更新のあと: ウィンドウを閉じてトレイにいた場合（--autostart なし）も出さない
        assert!(!show_window_on_launch(false, Some(Restart::Auto)));
        assert!(!show_window_on_launch(true, Some(Restart::Auto)));
    }

    // [UPD-025][UPD-054]
    #[test]
    fn automatic_update_leaves_a_notice_that_is_shown_once() {
        let db = Database::open_in_memory().unwrap();
        mark_auto_restart(&db, "0.3.0", "0.4.0", 1_000);
        assert_eq!(
            take_notice(&db, "0.3.0"),
            None,
            "起動し直すまでは知らせない"
        );

        assert_eq!(take_restart(&db, "0.4.0", 31_000), Some(Restart::Auto));
        // ウィンドウを開かないまま起動し直しても残る
        assert_eq!(take_restart(&db, "0.4.0", 90_000_000), None);
        assert_eq!(take_notice(&db, "0.4.0").as_deref(), Some("0.4.0"));
        assert_eq!(take_notice(&db, "0.4.0"), None, "1 回だけ");

        // 起動し直されるのが遅れても（印が古くても）、更新したことは知らせる。ウィンドウは通常どおりに出す
        mark_auto_restart(&db, "0.4.0", "0.5.0", 1_000);
        assert_eq!(
            take_restart(&db, "0.5.0", 1_000 + RESTART_MARKER_TTL_MS + 1),
            None
        );
        // その後さらに別のバージョンになっていたら、古い知らせは出さない
        assert_eq!(take_notice(&db, "0.6.0"), None);
        assert_eq!(take_notice(&db, "0.5.0"), None);
    }

    // [UPD-028]
    #[test]
    fn automatic_install_that_did_not_update_is_not_repeated() {
        let db = Database::open_in_memory().unwrap();
        mark_auto_restart(&db, "0.3.0", "0.4.0", 1_000);
        // 起動してみたら、バージョンが変わっていない（インストーラが失敗した等）
        assert_eq!(
            take_restart(&db, "0.3.0", 31_000),
            None,
            "通常の起動として扱う"
        );
        assert_eq!(auto_skip_version(&db).as_deref(), Some("0.4.0"));
        assert_eq!(
            take_notice(&db, "0.3.0"),
            None,
            "更新していないので知らせない"
        );

        // 壊れた印は無視する
        db.set_value(AUTO_RESTART_MARKER_KEY, "壊れた値").unwrap();
        assert_eq!(take_restart(&db, "0.3.0", 1_000), None);
        assert_eq!(db.get_value(AUTO_RESTART_MARKER_KEY).unwrap(), None);
    }

    /// ダウンロード失敗の固定の文からは、HTTP の状態コードだけを残す。
    // [LOG-020]
    #[test]
    fn download_network_error_keeps_the_http_status_only() {
        use kiroscribe_core::debug_log::{UpdateFailureCause, UpdateFailureKind};
        use tauri_plugin_updater::Error;
        let classified = |message: &str| classify_updater_error(&Error::Network(message.into()));
        for (message, status) in [
            ("Download request failed with status: 404 Not Found", 404u16),
            ("Download request failed with status: 403 Forbidden", 403),
            (
                "Download request failed with status: 503 Service Unavailable",
                503,
            ),
        ] {
            let (kind, cause, code, io_kind, os_error) = classified(message);
            assert_eq!(kind, UpdateFailureKind::Network, "{message}");
            assert_eq!(cause, UpdateFailureCause::HttpStatus, "{message}");
            assert_eq!(code, Some(status), "{message}");
            assert_eq!(io_kind, None);
            assert_eq!(os_error, None);
        }
        for message in [
            "Download request failed with status: 99 Not Found",
            "Download request failed with status: 4040 Not Found",
            "Download request failed with status: 40 Not Found",
            r"C:\Users\taro\Downloads\update (os error 5)",
            "network is unreachable",
        ] {
            let (kind, cause, code, _, _) = classified(message);
            assert_eq!(kind, UpdateFailureKind::Network, "{message}");
            assert_eq!(cause, UpdateFailureCause::Network, "{message}");
            assert_eq!(code, None, "{message}");
        }
    }
}
