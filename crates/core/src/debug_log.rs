//! デバッグ用のログ。不具合（会議を検出しなかった、録音が止まった など）の原因を、後から調べるための記録。
//!
//! - アプリのデータ保存先の `logs/` に、日ごとのファイル `kiroscribe-<年月日>.log` を作り、1 行に 1 つの出来事を JSON で書く
//! - [`KEEP_DAYS`] 日より前のファイルと、合計が [`MAX_TOTAL_BYTES`] を超えた分（古いものから）を消す。
//!   1 日のファイルは [`MAX_FILE_BYTES`] までで、それを超える分は書かない
//! - 「詳しい記録」（[`Level::Detail`]）は、利用者がオンにしてから [`VERBOSE_MS`] の間だけ書く
//!
//! 記録方式:
//! - ログへの書き込みは [`LogEvent`] の型付きイベントだけを受け付け、任意の文字列や任意の JSON 値は受け付けない
//! - API キー・文字起こし・メモ・議事録・チャットの本文・音声・AI に送った内容と返ってきた内容・ローカルのパス・利用者名・外部由来の自由記述エラー本文は書かない
//! - 文字列を整形する場合は、[`sanitize_text`] で API キーの書式をマスク処理してから [`MAX_TEXT_CHARS`] 文字までに切る

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDate, SecondsFormat, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::redact_api_keys;
use crate::time::{now_ms, Moment};

mod verbose;
use verbose::{at_ms, Verbose};

pub use crate::debug_log_schema::*;

/// 現行のログ行の書式バージョン。
pub const LINE_VERSION: u8 = 2;

/// ログを置くフォルダの名前（アプリのデータ保存先の中）。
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
pub(crate) const MAX_VALUES: usize = 1024;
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
    /// 書式の版（[`LINE_VERSION`]）
    pub v: u8,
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

/// 出来事の名前に使える書式か（英小文字・数字・`.`・`_`・`-` で、64 文字まで）。
pub fn valid_event_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        })
}

/// ログに書く文字列を整える: API キーの書式をマスク処理してから、[`MAX_TEXT_CHARS`] 文字で切る。
/// 自由文中のローカルパスの推測や URL クエリの書き換えは行わない。
pub fn sanitize_text(text: &str) -> String {
    let masked = redact_api_keys(text);
    if masked.chars().count() <= MAX_TEXT_CHARS {
        return masked;
    }
    let mut cut: String = masked.chars().take(MAX_TEXT_CHARS).collect();
    cut.push('…');
    cut
}

/// ログに残した値から、調べるたびに変わる経過と通知の時刻、最上位の `changed` を除く。
/// `changed` は、その行を変化で書いたかを示す値なので、最上位のオブジェクトからだけ除く。
/// 入れ子の `micStore.changed`（Start か Stop が変わった記録）は、変化の判定に含める。
/// `notifiedAtMs` は、ホストが通知を受けた時刻（`receivedAt`）で、タブがマイクを使っているあいだ約 5 秒ごとに変わる。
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

pub(crate) fn count_values(value: &Value) -> usize {
    1 + match value {
        Value::Array(items) => items.iter().map(count_values).sum(),
        Value::Object(map) => map.values().map(count_values).sum(),
        _ => 0,
    }
}

/// 値の数を `budget` までにする。
/// 上限を超えるときは、要素の多い配列の末尾から要素を落とす。
/// [`PROTECTED_ARRAYS`] は、ほかに短くできる配列があるあいだは落とさない。
/// 配列を落としても超えるときは、要素の多いオブジェクトから欄を 1 つずつ落とす。
pub(crate) fn shrink_to_budget(value: &mut Value, budget: usize) {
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
        (Step::Key(key), Value::Object(map)) => map
            .get_mut(key)
            .is_some_and(|child| pop_at(child, &path[1..])),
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

fn walk_objects(
    value: &Value,
    path: &mut Vec<Step>,
    best_len: &mut usize,
    best_path: &mut Vec<Step>,
) {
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

/// ログに書く時刻の書式（RFC 3339、ミリ秒まで、PC の時刻帯）。
pub fn format_time<Tz: TimeZone>(at: &DateTime<Tz>) -> String {
    at.with_timezone(&Local)
        .to_rfc3339_opts(SecondsFormat::Millis, false)
}

/// UNIX ミリ秒の時刻を、[`format_time`] の書式にする。
pub fn format_ms(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|t| format_time(&t))
        .unwrap_or_default()
}

struct Writer {
    verbose: Option<Verbose>,
    /// 保存した期限を消すまで保持する。
    expired: Option<i64>,
    /// いま書いているファイルの日付
    day: Option<NaiveDate>,
    /// その日のファイルの大きさ
    size: u64,
    /// その日の上限に達したことを書いたか
    capped: bool,
}

/// デバッグ用のログ。アプリに 1 つ置き、どのスレッドからでも書ける。
/// `Clone` は同じ内部状態（ロック・出力先）を共有する。
#[derive(Clone)]
pub struct DebugLog {
    inner: Arc<DebugLogInner>,
    clock: fn() -> Moment,
}

struct DebugLogInner {
    dir: PathBuf,
    writer: Mutex<Writer>,
}

/// 既存のログファイルから読み取った、前回起動の要約。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviousSessionSummary {
    /// 前回起動の `app.started` の時刻（保持期間のファイルに残っていれば）
    pub prev_started_at: Option<String>,
    /// 前回起動で最後に記録された既知イベント名
    pub last_event: Option<String>,
    /// 前回起動で最後に記録されたイベントの時刻（RFC 3339）
    pub last_event_at: Option<String>,
    /// 前回起動で完了せずに残っていた処理の区分
    pub active_work: Vec<ActiveWorkKind>,
    /// 前回起動に `app.exit` が記録されていたか
    pub ended_with_exit: bool,
    /// 前回起動に `app.panic` が記録されていたか
    pub had_panic: bool,
    /// 前回起動で `app.session_ending`（`query` または `ending`）を受け、取り消されていなかったか
    pub had_session_ending: bool,
    /// 前回起動で 1 日のログ上限（`log.file.full`）に達していたか
    pub hit_log_full: bool,
    /// 前回起動が `update.installing`（失敗・見送りなし）のまま終わっていたか
    pub ended_with_update_installing: bool,
}

impl DebugLog {
    /// `dir`（ふつうはアプリのデータ保存先の `logs/`）にログを書く。フォルダを作る。
    /// 古いファイルは、最初の 1 行を書くとき（と、日付が変わったとき）に消す。
    pub fn open(dir: impl Into<PathBuf>) -> io::Result<Self> {
        Self::open_with_clock(dir, Moment::now)
    }

    pub fn open_with_clock(dir: impl Into<PathBuf>, clock: fn() -> Moment) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(Self {
            clock,
            inner: Arc::new(DebugLogInner {
                dir,
                writer: Mutex::new(Writer {
                    day: None,
                    verbose: None,
                    expired: None,
                    size: 0,
                    capped: false,
                }),
            }),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.inner.dir
    }

    fn writer(&self) -> std::sync::MutexGuard<'_, Writer> {
        self.inner
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn record(&self, event: LogEvent) {
        self.record_and_check_expiry(event);
    }

    /// 書き込み順と時計を確認する順をそろえる。今回の書き込みで期限を過ぎた場合は true を返す。
    pub fn record_and_check_expiry(&self, event: LogEvent) -> bool {
        let mut writer = self.writer();
        let now = (self.clock)();
        self.write_event(&mut writer, at_ms(now.wall_ms), now, event)
    }

    /// パニックフックから呼ぶ書き込み。
    /// 同一スレッドが書き込みロックを保持したままパニックした場合にデッドロックしないよう、
    /// 短い待機付きの `try_lock` を使い、毒化されたロックも回復して書き込む。
    pub fn record_panic(&self, event: LogEvent) -> bool {
        self.record_panic_at(at_ms(now_ms()), event)
    }

    pub fn record_panic_at<Tz: TimeZone>(&self, at: DateTime<Tz>, event: LogEvent) -> bool {
        let at = at.with_timezone(&Local);
        let mut guard = None;
        for attempt in 0..40 {
            match self.inner.writer.try_lock() {
                Ok(locked) => {
                    guard = Some(locked);
                    break;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    guard = Some(poisoned.into_inner());
                    break;
                }
                Err(TryLockError::WouldBlock) => {
                    if attempt < 39 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
        let Some(mut writer) = guard else {
            return false;
        };
        let line = event.into_line(format_time(&at));
        self.append(&mut writer, at, line);
        true
    }

    /// 「詳しい記録」の期限が `at` までに過ぎていたら、オフに戻し、戻したこと（`log.verbose.ended`）を
    /// `at` の日のファイルに 1 行書く。戻したなら、過ぎた期限を返す（同じ期限について 1 回だけ）。
    /// アプリを止めている間に期限が過ぎたときは、起動して期限を読み込んだあとに呼ぶ。
    pub fn expire_verbose_at<Tz: TimeZone>(&self, at: DateTime<Tz>) -> Option<i64> {
        let ms = at.timestamp_millis();
        self.expire_verbose(
            &mut self.writer(),
            at.with_timezone(&Local),
            Moment::simulated(ms, ms),
        )
    }

    fn expire_verbose(&self, writer: &mut Writer, at: DateTime<Local>, now: Moment) -> Option<i64> {
        let timer = writer.verbose.as_ref()?;
        let until = timer.deadline(now);
        if now.since(timer.end) < 0 {
            return None;
        }
        writer.verbose = None;
        writer.expired = Some(until);
        let line = LogEvent::LogVerboseEnded { until_ms: until }.into_line(format_time(&at));
        self.append(writer, at, line);
        Some(until)
    }

    /// 自動でオフに戻した期限を 1 回だけ返す。
    pub fn take_expired(&self) -> Option<i64> {
        self.writer().expired.take()
    }

    /// 指定時刻の出来事を書く。
    pub fn record_at<Tz: TimeZone>(&self, at: DateTime<Tz>, event: LogEvent) {
        let ms = at.timestamp_millis();
        self.write_event(
            &mut self.writer(),
            at.with_timezone(&Local),
            Moment::simulated(ms, ms),
            event,
        );
    }

    fn write_event(
        &self,
        writer: &mut Writer,
        at: DateTime<Local>,
        now: Moment,
        event: LogEvent,
    ) -> bool {
        let expired = self.expire_verbose(writer, at, now).is_some();
        if event.level() != Level::Detail || writer.verbose.is_some() {
            let line = event.into_line(format_time(&at));
            self.append(writer, at, line);
        }
        expired
    }

    fn append(&self, writer: &mut Writer, at: DateTime<Local>, line: Line) {
        let day = at.date_naive();
        if writer.day != Some(day) {
            // 日付が変わったら（起動して最初の 1 行も）、古いファイルを消してから、その日のファイルに移る
            self.prune(day);
            writer.day = Some(day);
            let path = self.inner.dir.join(file_name(day));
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
            let marker = LogEvent::LogFileFull.into_line(line.at.clone());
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
            .open(self.inner.dir.join(file_name(day)))?;
        file.write_all(text.as_bytes())
    }

    /// ログのファイル（古い順）。
    pub fn files(&self) -> Vec<PathBuf> {
        list_files(&self.inner.dir)
            .into_iter()
            .map(|(_, path, _)| path)
            .collect()
    }

    /// 新しい `app.started` を書く前に呼び、既存のログファイルから前回起動の終了状況と進行中だった処理を読む。
    /// ログファイルがない、または有効な行が 1 行もなければ `None` を返す。
    pub fn inspect_previous_session(&self) -> Option<PreviousSessionSummary> {
        let files = list_files(&self.inner.dir);
        if files.is_empty() {
            return None;
        }
        let mut last_event: Option<String> = None;
        let mut last_event_at: Option<String> = None;
        let mut found_last = false;
        let mut collected_rev: Vec<SessionProbeLine> = Vec::new();
        let mut found_started = false;

        'files: for (_, path, _) in files.into_iter().rev() {
            let Ok(bytes) = fs::read(&path) else {
                continue;
            };
            let content = String::from_utf8_lossy(&bytes);
            for raw_line in content.rsplit('\n') {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !found_last {
                    if let Ok(probe) = serde_json::from_str::<SessionProbeLine>(trimmed) {
                        found_last = true;
                        if is_known_event(&probe.event) {
                            last_event = Some(probe.event.clone());
                        }
                        last_event_at = probe.at.clone().filter(|at| is_safe_rfc3339(at));
                        if is_session_replay_event(&probe.event) {
                            let is_started = probe.event == "app.started";
                            collected_rev.push(probe);
                            if is_started {
                                found_started = true;
                                break 'files;
                            }
                        }
                        continue;
                    }
                }
                if !might_be_session_event(trimmed) {
                    continue;
                }
                let Ok(probe) = serde_json::from_str::<SessionProbeLine>(trimmed) else {
                    continue;
                };
                if is_session_replay_event(&probe.event) {
                    let is_started = probe.event == "app.started";
                    collected_rev.push(probe);
                    if is_started {
                        found_started = true;
                        break 'files;
                    }
                }
            }
        }

        if !found_last && collected_rev.is_empty() {
            return None;
        }

        collected_rev.reverse();
        let mut prev_started_at: Option<String> = None;
        let mut ended_with_exit = false;
        let mut had_panic = false;
        let mut had_session_ending = false;
        let mut hit_log_full = false;
        let mut update_installing = false;
        let mut enhance_notes: HashSet<String> = HashSet::new();
        let mut chat_notes: HashSet<String> = HashSet::new();
        let mut recording_notes: HashSet<String> = HashSet::new();
        let mut finishing_notes: HashSet<String> = HashSet::new();

        for probe in collected_rev {
            let note_id = probe
                .fields
                .get("noteId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            match probe.event.as_str() {
                "app.started" => {
                    if found_started {
                        prev_started_at = probe.at.filter(|at| is_safe_rfc3339(at));
                    }
                }
                "app.exit" => {
                    ended_with_exit = true;
                }
                "app.panic" => {
                    had_panic = true;
                }
                "app.session_ending" => match probe.fields.get("phase").and_then(Value::as_str) {
                    Some("query" | "ending") => had_session_ending = true,
                    Some("cancelled") => had_session_ending = false,
                    _ => {}
                },
                "log.file.full" => {
                    hit_log_full = true;
                }
                "ai.started" => match probe.fields.get("kind").and_then(Value::as_str) {
                    Some("enhance") => {
                        enhance_notes.insert(note_id);
                    }
                    Some("chat") => {
                        chat_notes.insert(note_id);
                    }
                    _ => {}
                },
                "ai.finished" | "ai.cancelled" | "ai.failed" => {
                    match probe.fields.get("kind").and_then(Value::as_str) {
                        Some("enhance") => {
                            enhance_notes.remove(&note_id);
                        }
                        Some("chat") => {
                            chat_notes.remove(&note_id);
                        }
                        _ => {}
                    }
                }
                "recording.started" => {
                    finishing_notes.remove(&note_id);
                    recording_notes.insert(note_id);
                }
                "recording.stopping" => {
                    recording_notes.remove(&note_id);
                    finishing_notes.insert(note_id);
                }
                "recording.stopped" => {
                    recording_notes.remove(&note_id);
                    finishing_notes.remove(&note_id);
                }
                "update.installing" => {
                    update_installing = true;
                }
                "update.download_failed" | "update.install_postponed" => {
                    update_installing = false;
                }
                "update.install_failed" => {
                    update_installing = false;
                    // Windows の更新ハンドオフ直前に app.exit を書いたあとでインストーラ起動に失敗した場合、
                    // プロセスは継続しているため終了済み扱いを戻す
                    ended_with_exit = false;
                }
                _ => {}
            }
        }

        let mut active_work = Vec::new();
        if !recording_notes.is_empty() {
            active_work.push(ActiveWorkKind::Recording);
        }
        if !finishing_notes.is_empty() {
            active_work.push(ActiveWorkKind::RecordingFinishing);
        }
        if !enhance_notes.is_empty() {
            active_work.push(ActiveWorkKind::Enhance);
        }
        if !chat_notes.is_empty() {
            active_work.push(ActiveWorkKind::Chat);
        }
        if update_installing {
            active_work.push(ActiveWorkKind::UpdateInstalling);
        }

        Some(PreviousSessionSummary {
            prev_started_at,
            last_event,
            last_event_at,
            active_work,
            ended_with_exit,
            had_panic,
            had_session_ending,
            hit_log_full,
            ended_with_update_installing: update_installing,
        })
    }

    /// `today` から数えて [`KEEP_DAYS`] 日より前のファイルを消し、合計が [`MAX_TOTAL_BYTES`] を超えるなら、
    /// 古いファイルから消す（今日のファイルは消さない）。
    pub fn prune(&self, today: NaiveDate) {
        let oldest_kept = today - chrono::Duration::days(KEEP_DAYS - 1);
        let mut kept = Vec::new();
        for (day, path, size) in list_files(&self.inner.dir) {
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

/// OS 起動からの経過時間（ミリ秒）。取得できない環境では `None`。
/// Windows の `GetTickCount64` はスリープ・休止の時間も含む。
pub fn os_uptime_ms() -> Option<u64> {
    #[cfg(windows)]
    {
        // SAFETY: GetTickCount64 は引数を持たず、システム起動からの経過ミリ秒を返す。
        Some(unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() })
    }
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/uptime").ok()?;
        let secs: f64 = text.split_whitespace().next()?.parse().ok()?;
        (secs.is_finite() && secs >= 0.0).then_some((secs * 1000.0) as u64)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        None
    }
}

/// 前回起動時と今回起動時の時刻・OS 稼働時間から、間に OS が再起動したかを判定する。
/// 判定に必要な稼働時間が欠けている場合や時計が大きく戻された場合は `None`。
pub fn detect_os_reboot(
    prev_started_at_ms: i64,
    prev_uptime_ms: Option<u64>,
    curr_started_at_ms: i64,
    curr_uptime_ms: Option<u64>,
) -> Option<bool> {
    let (prev_up, curr_up) = (prev_uptime_ms?, curr_uptime_ms?);
    if curr_up < prev_up {
        return Some(true);
    }
    if curr_started_at_ms < prev_started_at_ms {
        return None;
    }
    let wall_elapsed = (curr_started_at_ms - prev_started_at_ms) as u64;
    let uptime_delta = curr_up - prev_up;
    // NTP の微調整やスリープ復帰の揺らぎを吸収するため 15 秒の余裕を取る
    const TOLERANCE_MS: u64 = 15_000;
    let boot_shifted = wall_elapsed > uptime_delta.saturating_add(TOLERANCE_MS);
    let booted_since_prev_start = curr_up <= wall_elapsed.saturating_add(TOLERANCE_MS);
    Some(boot_shifted && booted_since_prev_start)
}

#[derive(Deserialize)]
struct SessionProbeLine {
    #[serde(default)]
    at: Option<String>,
    event: String,
    #[serde(default)]
    fields: Map<String, Value>,
}

const SESSION_REPLAY_EVENTS: &[&str] = &[
    "app.started",
    "app.exit",
    "app.panic",
    "app.session_ending",
    "log.file.full",
    "ai.started",
    "ai.finished",
    "ai.cancelled",
    "ai.failed",
    "recording.started",
    "recording.stopping",
    "recording.stopped",
    "update.installing",
    "update.download_failed",
    "update.install_failed",
    "update.install_postponed",
];

fn is_session_replay_event(event: &str) -> bool {
    SESSION_REPLAY_EVENTS.contains(&event)
}

fn might_be_session_event(line: &str) -> bool {
    SESSION_REPLAY_EVENTS.iter().any(|ev| line.contains(ev))
}

#[derive(Deserialize)]
struct FullMarkerProbe {
    event: String,
}

/// ファイルの最後の行が、上限に達したことを書いた行か（新形式 `v: 2` と旧形式の両方を認識する）。
fn ends_with_full_marker(path: &Path) -> bool {
    const TAIL: u64 = 512;
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    if file
        .seek(SeekFrom::Start(len.saturating_sub(TAIL)))
        .is_err()
    {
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
        .and_then(|line| serde_json::from_str::<FullMarkerProbe>(line).ok())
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
    files.sort_by_key(|(day, _, _)| *day);
    files
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use serde_json::json;

    use super::*;
    use crate::error::{
        AudioErrorKind, AudioOp, CoreError, ErrorDiagnostic, ErrorKind, IoErrorKind, ServiceName,
    };

    fn at(text: &str) -> DateTime<Local> {
        DateTime::parse_from_rfc3339(text)
            .unwrap()
            .with_timezone(&Local)
    }

    fn lines(path: &Path) -> Vec<Line> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// 出来事は日ごとのファイルに 1 行の JSON（書式バージョン v: 2）で書かれ、日付が変わると新しいファイルになる。
    // [LOG-001]
    #[test]
    fn writes_one_json_line_per_event_into_a_file_per_day() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record_at(
            at("2026-11-27T10:00:00+09:00"),
            LogEvent::AppStarted {
                app_version: "0.5.0".into(),
                os: "Windows 11 Pro 24H2".into(),
                os_build: Some("26100.2314".into()),
                arch: "x86_64",
                autostart: false,
            },
        );
        log.record_at(
            at("2026-11-27T10:01:00+09:00"),
            LogEvent::UiLoaded { view: UiView::Main },
        );
        log.record_at(
            at("2026-11-28T09:00:00+09:00"),
            LogEvent::AppExit { reason: None },
        );

        let files = log.files();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].file_name().unwrap(), "kiroscribe-20261127.log");
        assert_eq!(files[1].file_name().unwrap(), "kiroscribe-20261128.log");

        let day1 = lines(&files[0]);
        assert_eq!(day1.len(), 2);
        assert_eq!(day1[0].v, LINE_VERSION);
        assert_eq!(day1[0].event, "app.started");
        assert_eq!(day1[0].source, Source::App);
        assert_eq!(day1[0].fields["appVersion"], "0.5.0");
        assert_eq!(day1[1].v, LINE_VERSION);
        assert_eq!(day1[1].event, "ui.loaded");
        assert_eq!(day1[1].source, Source::Ui);
        assert_eq!(day1[1].fields["view"], "main");
        assert_eq!(lines(&files[1])[0].event, "app.exit");
    }

    /// 7 日より前のファイルと、合計が 20 MB を超えた古いファイルは消える（ログ以外のファイルは消さない）。
    // [LOG-002]
    #[test]
    fn old_and_oversized_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let make = |day: &str, bytes: usize| {
            fs::write(
                dir.path().join(format!("kiroscribe-{day}.log")),
                vec![b'x'; bytes],
            )
            .unwrap();
        };
        make("20261120", 10); // 7 日前 → 消える
        make("20261121", 8 * 1024 * 1024); // 6 日前 → 合計が 20 MB を超えるので消える
        make("20261122", 8 * 1024 * 1024);
        make("20261123", 8 * 1024 * 1024);
        fs::write(dir.path().join("other.txt"), b"keep").unwrap();

        let log = DebugLog::open(dir.path()).unwrap();
        log.record_at(
            at("2026-11-27T10:00:00+09:00"),
            LogEvent::AppExit { reason: None },
        );

        let names: Vec<String> = log
            .files()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec![
                "kiroscribe-20261122.log",
                "kiroscribe-20261123.log",
                "kiroscribe-20261127.log",
            ]
        );
        assert!(dir.path().join("other.txt").exists());
    }

    fn check_verbose_rollback(rollback_ms: i64) {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let start = at("2026-11-27T10:00:00+09:00").timestamp_millis();
        let until = start + VERBOSE_MS;
        log.set_verbose_until(Some(until));
        let mid = start + VERBOSE_MS / 2;
        assert_eq!(log.verbose_until(Moment::simulated(mid, mid)), Some(until));
        let adjusted = until - rollback_ms;
        let displayed = log.verbose_until(Moment::simulated(mid - rollback_ms, mid));
        assert!(log
            .verbose_until(Moment::simulated(adjusted - 1, until - 1))
            .is_some());
        let end = Local.timestamp_millis_opt(adjusted).unwrap();
        assert_eq!(
            log.expire_verbose(&mut log.writer(), end, Moment::simulated(adjusted, until)),
            Some(adjusted)
        );
        assert_eq!(displayed, Some(adjusted));
        assert_eq!(log.verbose_until(Moment::simulated(adjusted, until)), None);
        let events = lines(&dir.path().join(file_name(end.date_naive())));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].fields["until"], format_ms(adjusted));

        log.set_verbose_until(Some(adjusted));
        assert_eq!(
            log.expire_verbose_at(end - chrono::Duration::milliseconds(1)),
            None
        );
        assert_eq!(log.expire_verbose_at(end), Some(adjusted));
    }

    // [LOG-067]
    #[test]
    fn verbose_rollback_30s() {
        check_verbose_rollback(30_000);
    }

    // [LOG-067]
    #[test]
    fn verbose_rollback_10m() {
        check_verbose_rollback(600_000);
    }

    /// 「詳しい記録」がオンの間だけ detail を書き、期限が過ぎたら自動でオフに戻して記録する。
    // [LOG-010][LOG-068]
    #[test]
    fn detail_is_written_only_until_the_verbose_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let start = at("2026-11-27T10:00:00+09:00");
        let until = start.timestamp_millis() + VERBOSE_MS;
        let note_id = SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111");

        log.record_at(
            start,
            LogEvent::TranscriptionStarted {
                note_id: note_id.clone(),
                bytes: 100,
            },
        );
        assert!(!dir.path().join("kiroscribe-20261127.log").exists());

        log.set_verbose_until(Some(until));
        log.record_at(
            start + chrono::Duration::minutes(1),
            LogEvent::TranscriptionStarted {
                note_id: note_id.clone(),
                bytes: 200,
            },
        );
        let after_deadline = Local.timestamp_millis_opt(until + 1000).unwrap();
        log.record_at(
            after_deadline,
            LogEvent::TranscriptionStarted {
                note_id: note_id.clone(),
                bytes: 300,
            },
        );

        assert_eq!(
            log.verbose_until(Moment::simulated(
                after_deadline.timestamp_millis(),
                after_deadline.timestamp_millis()
            )),
            None
        );
        assert_eq!(log.take_expired(), Some(until));
        assert_eq!(log.take_expired(), None);
        assert_eq!(
            lines(&dir.path().join("kiroscribe-20261127.log"))[0].fields["bytes"],
            200
        );
        let ended = lines(&dir.path().join("kiroscribe-20261128.log"));
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].v, LINE_VERSION);
        assert_eq!(ended[0].event, "log.verbose.ended");
    }

    /// アプリを止めている間に期限が過ぎても、起動時にオフへ戻し、今日のファイルに 1 回だけ書く。
    // [LOG-068]
    #[test]
    fn a_deadline_passed_while_stopped_is_ended_once_in_todays_file() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let yesterday = at("2026-11-27T10:00:00+09:00").timestamp_millis();
        let today = at("2026-11-29T09:00:00+09:00");

        log.set_verbose_until(Some(yesterday));
        assert_eq!(log.expire_verbose_at(today), Some(yesterday));
        assert_eq!(log.expire_verbose_at(today), None);
        assert_eq!(
            log.verbose_until(Moment::simulated(
                today.timestamp_millis(),
                today.timestamp_millis()
            )),
            None
        );

        log.record_at(
            today,
            LogEvent::AppStarted {
                app_version: "0.5.0".into(),
                os: "Windows 11".into(),
                os_build: None,
                arch: "x86_64",
                autostart: false,
            },
        );
        let written = lines(&dir.path().join("kiroscribe-20261129.log"));
        assert_eq!(written.len(), 2);
        assert_eq!(written[0].event, "log.verbose.ended");
        assert_eq!(written[0].fields["until"], format_ms(yesterday));
        assert_eq!(written[1].event, "app.started");
    }

    /// 1 日のファイルが上限に達したら、上限の行（v: 2）を書いて止め、再起動しても続きは書かない。
    /// 旧版（版なし）の `log.file.full` で終わっている日も同様に上限とみなす。
    // [LOG-002]
    #[test]
    fn a_full_day_stays_full_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kiroscribe-20261127.log");
        let mut seed = vec![b'a'; (MAX_FILE_BYTES - 11) as usize];
        seed.push(b'\n');
        fs::write(&path, seed).unwrap();

        let log = DebugLog::open(dir.path()).unwrap();
        log.record_at(
            at("2026-11-27T10:00:00+09:00"),
            LogEvent::AppExit { reason: None },
        );
        log.record_at(at("2026-11-27T10:01:00+09:00"), LogEvent::LogBundleSaving);
        let size_after_cap = fs::metadata(&path).unwrap().len();

        let restarted = DebugLog::open(dir.path()).unwrap();
        restarted.record_at(at("2026-11-27T10:02:00+09:00"), LogEvent::LogBundleSaving);
        assert_eq!(fs::metadata(&path).unwrap().len(), size_after_cap);
        assert!(ends_with_full_marker(&path));

        // 旧版の版なし `log.file.full` で終わるファイルも上限と認識する。
        let legacy_path = dir.path().join("kiroscribe-20261128.log");
        fs::write(
            &legacy_path,
            "{\"at\":\"2026-11-28T10:00:00.000+09:00\",\"level\":\"info\",\"source\":\"app\",\"event\":\"log.file.full\"}\n",
        )
        .unwrap();
        assert!(ends_with_full_marker(&legacy_path));
        let before = fs::metadata(&legacy_path).unwrap().len();
        restarted.record_at(
            at("2026-11-28T10:05:00+09:00"),
            LogEvent::AppExit { reason: None },
        );
        assert_eq!(fs::metadata(&legacy_path).unwrap().len(), before);
    }

    /// 値の数が 1,024 を超えるときは、保護外の大きい配列の末尾から落とし、空のオブジェクトを残さない。
    /// `changed` と `sessions` は、保護外の配列を短くできるあいだは落とさない。
    // [LOG-041][LOG-063][LOG-064]
    #[test]
    fn bulky_arrays_are_shortened_without_empty_objects() {
        let entries: Vec<Value> = (0..180)
            .map(|i| {
                json!({
                    "name": format!("app{i}.exe"),
                    "location": "ProgramFiles",
                    "inUse": false,
                    "start": "1",
                    "stop": "2",
                    "sinceStartSec": i,
                    "sinceStopSec": i
                })
            })
            .collect();
        let mut fields = json!({
            "verdict": "noMicUse",
            "micStore": {
                "opened": true,
                "entries": entries,
                "changed": [
                    { "name": "slack.exe", "location": "AppDataLocal", "start": "1", "stop": "2" },
                    { "name": "zoom.exe", "location": "ProgramFiles", "start": "3", "stop": "4" }
                ]
            },
            "captureSessions": {
                "opened": true,
                "sessions": [
                    { "name": "discord.exe", "state": "active", "count": 1 }
                ]
            },
            "browser": { "processes": [] }
        });
        assert!(count_values(&fields) > MAX_VALUES);
        shrink_to_budget(&mut fields, MAX_VALUES);
        assert!(count_values(&fields) <= MAX_VALUES);

        let kept = fields["micStore"]["entries"].as_array().unwrap();
        assert!(!kept.is_empty());
        assert!(kept.len() < 180);
        assert!(kept.iter().all(|item| {
            item.as_object()
                .is_some_and(|map| map.contains_key("name") && map.contains_key("start"))
        }));
        assert_eq!(fields["micStore"]["changed"].as_array().unwrap().len(), 2);
        assert_eq!(
            fields["captureSessions"]["sessions"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    /// 保護する配列は、ほかの配列を削り終えてから削る。配列を削り終えても超えるときは、オブジェクトの欄を削る。
    // [LOG-063][LOG-064]
    #[test]
    fn protected_arrays_shrink_last_and_object_fields_after_them() {
        let source = json!({
            "changed": [1, 2, 3, 4, 5],
            "others": [1, 2, 3],
            "sessions": [1, 2, 3, 4, 5],
            "users": [1, 2, 3, 4, 5]
        });
        let len = |fields: &Value, key: &str| {
            fields
                .get(key)
                .and_then(Value::as_array)
                .map_or(0, Vec::len)
        };
        let total = count_values(&source);
        let protected = |fields: &Value| {
            ["changed", "sessions", "users"]
                .iter()
                .map(|key| len(fields, key))
                .sum::<usize>()
        };

        let mut fields = source.clone();
        shrink_to_budget(&mut fields, total - 2);
        assert_eq!(fields["others"], json!([1]), "末尾から削る");
        assert_eq!(protected(&fields), 15);

        let mut fields = source.clone();
        shrink_to_budget(&mut fields, total - 5);
        assert_eq!(len(&fields, "others"), 0, "ほかの配列を先に削る");
        assert!(protected(&fields) < 15, "{fields}");
        assert!(count_values(&fields) <= total - 5);

        let mut fields = json!({ "a": 1, "b": 2, "c": [1], "changed": [1] });
        shrink_to_budget(&mut fields, 2);
        assert_eq!(len(&fields, "c") + len(&fields, "changed"), 0);
        assert!(count_values(&fields) <= 2, "{fields}");
        assert!(fields.as_object().unwrap().len() < 4, "{fields}");
    }

    /// API キーの書式は文字数上限（300 文字）で切る前にマスク処理し、パス推測や誤変換を行わない。
    // [LOG-062]
    #[test]
    fn sanitize_text_redacts_api_keys_before_truncating_without_path_guessing() {
        // 300 文字境界をまたぐ API キーも、先にマスク処理してから切る。
        let prefix = "あ".repeat(295);
        let with_key = format!("{prefix}sk-proj-secret1234567890abcdef");
        let sanitized = sanitize_text(&with_key);
        assert!(!sanitized.contains("secret1234567890"), "{sanitized}");
        assert!(sanitized.ends_with('…'), "{sanitized}");
        assert_eq!(sanitized.chars().count(), MAX_TEXT_CHARS + 1);

        // API キー以外の通常表記・記号・日時・イベント名は壊さない。
        for sample in [
            "2026-12-06T12:34:56.789+09:00",
            "1/2",
            "マイク/スピーカー",
            "recording.start_failed",
            "error: access denied (os error 5)",
            "https://meet.google.com/abc-defg-hij?authuser=0",
        ] {
            assert_eq!(sanitize_text(sample), sample, "非秘密文字列を改変しない");
        }
    }

    /// 各種ローカルパス・利用者名・外部エラー文が、構造化イベントや IPC 許可リスト経由でログに一切入らない。
    /// 混在区切り・空白末尾・二重エスケープ・後続エラー文などの書式が、出どころで除外されることを確かめる。
    // [LOG-008][LOG-009][LOG-059][LOG-060][LOG-061]
    #[test]
    fn structured_events_and_ui_ipc_never_persist_paths_users_or_free_text() {
        let sensitive_samples = [
            // 各種 Windows/POSIX/UNC/デバイス/環境変数/file URI/混在区切り/ひらがな組織名/空白末尾
            r"C:\Users\taro\Documents\report.txt",
            r"C:\Users\山田 太郎\OneDrive - さくら商事\資料.docx",
            r"C:/Users/taro/My Documents\顧客\a.docx",
            r"D:\顧客\株式会社 ABC",
            r"D:\顧客\ABC社 よくある質問.pdf",
            r"C:\Users\taro、D:\顧客\案件",
            r"\\fileserver\share\案件\秘密.xlsx",
            r"\\?\UNC\server\share\顧客\a.txt",
            r"\\.\UNC\server\share\顧客\a.txt",
            r"\\?\C:\Users\taro\AppData\Local\kiroscribe.db",
            r"%USERPROFILE%\Documents\案件.txt",
            "file:///C:/Users/taro/Desktop/memo.pdf",
            "/home/taro/work/secret.txt",
            "/Users/taro/Documents/secret.txt",
            // 後ろに続くエラー文
            r#"C:\Users\taro\a.db (os error 5) - Access is denied because "locked""#,
            // 二重エスケープ・クエリ付き URL
            r"C:\\Users\\taro\\Documents\\secret.txt",
            "https://releases.example.com/app.exe?X-Amz-Signature=deadbeef&token=secret",
            // API キー
            "sk-ant-api03-secret-token-1234567890",
        ];

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-06T12:00:00+09:00");

        for sample in sensitive_samples {
            // 1. IPC 経由の ui.command_failed / ui.error / ui.unhandled_rejection / 未知イベント
            log.record_at(
                now,
                LogEvent::from_ui_ipc(
                    "error",
                    "ui.command_failed",
                    Some(json!({
                        "command": "add_search_folder",
                        "kind": "commandError",
                        "message": sample,
                        "extra": sample,
                    })),
                ),
            );
            log.record_at(
                now,
                LogEvent::from_ui_ipc(
                    "error",
                    "ui.error",
                    Some(json!({
                        "view": "main",
                        "kind": "TypeError",
                        "message": sample,
                        "file": sample,
                        "line": 42,
                    })),
                ),
            );
            log.record_at(
                now,
                LogEvent::from_ui_ipc(
                    "error",
                    "ui.unhandled_rejection",
                    Some(json!({
                        "view": "popup",
                        "kind": "Error",
                        "message": sample,
                    })),
                ),
            );
            log.record_at(
                now,
                LogEvent::from_ui_ipc("info", sample, Some(json!({ "text": sample }))),
            );
            // 2. ノート ID にパスや利用者名が渡された場合
            log.record_at(
                now,
                LogEvent::RecordingStartFailed {
                    note_id: SafeNoteId::from_raw(sample),
                    auto: None,
                    op: RecordingStartOp::LoadNote,
                    diagnostic: ErrorDiagnostic::from_core(&CoreError::audio(sample)),
                },
            );
            // 3. 起動失敗（SQLite / IO のエラーメッセージにパスが含まれる場合）
            let io_err = std::io::Error::from_raw_os_error(5);
            log.record_at(
                now,
                LogEvent::AppStartFailed {
                    op: StartupOp::DbOpen,
                    target: StartupTarget::Database,
                    file: Some(AppFixedFile::KiroscribeDb),
                    diagnostic: ErrorDiagnostic::from_core(&CoreError::Io(io_err)),
                },
            );
        }

        let written = fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        for forbidden in [
            "taro",
            "山田",
            "さくら商事",
            "顧客",
            "案件",
            "株式会社 ABC",
            "よくある質問",
            "fileserver",
            "USERPROFILE",
            "secret",
            "deadbeef",
            "sk-ant-",
            "Access is denied",
            "locked",
            "?<query>",
        ] {
            assert!(
                !written.contains(forbidden),
                "除外すべき文字列 {forbidden:?} がログに残っています: {written}"
            );
        }

        // 診断に必要な固定分類・コード（コマンド名・エラー分類・osError・固定ファイル名）は残る。
        let parsed = lines(&dir.path().join("kiroscribe-20261206.log"));
        assert!(parsed.iter().any(|l| {
            l.event == "ui.command_failed"
                && l.fields["command"] == "add_search_folder"
                && l.fields["kind"] == "commandError"
                && l.fields.get("message").is_none()
        }));
        assert!(parsed.iter().any(|l| {
            l.event == "app.start_failed"
                && l.fields["op"] == "dbOpen"
                && l.fields["target"] == "database"
                && l.fields["file"] == "kiroscribe.db"
                && l.fields["kind"] == "io"
                && l.fields["osError"] == 5
        }));
        assert!(parsed.iter().any(|l| {
            l.event == "recording.start_failed"
                && l.fields["noteId"] == "invalid"
                && l.fields["op"] == "loadNote"
                && l.fields["kind"] == "audio"
        }));
    }

    /// `ui.error` の `file` / `line` はアプリ同梱アセット名だけを残し、ローカルパスや外部 URL は落とす。
    // [LOG-008][LOG-060]
    #[test]
    fn ui_error_keeps_only_bundled_asset_file_and_line() {
        let valid = LogEvent::from_ui_ipc(
            "error",
            "ui.error",
            Some(json!({
                "view": "main",
                "kind": "TypeError",
                "file": "assets/index-Ab12Cd34.js",
                "line": 128,
                "message": r"Cannot read C:\Users\taro\secret.txt"
            })),
        )
        .into_line("2026-12-06T12:00:00.000+09:00".into());
        assert_eq!(valid.fields["file"], "assets/index-Ab12Cd34.js");
        assert_eq!(valid.fields["line"], 128);
        assert!(valid.fields.get("message").is_none());

        let rejected = LogEvent::from_ui_ipc(
            "error",
            "ui.error",
            Some(json!({
                "view": "main",
                "kind": "Error",
                "file": r"C:\Users\taro\src\main.tsx",
                "line": 42
            })),
        )
        .into_line("2026-12-06T12:00:00.000+09:00".into());
        assert!(rejected.fields.get("file").is_none());
        assert!(rejected.fields.get("line").is_none());
    }

    /// `CoreError::diagnostic` は HTTP ステータス・SQLite 拡張コード・OS エラー番号を抽出し、元の文字列を保持しない。
    // [LOG-059]
    #[test]
    fn core_error_diagnostic_extracts_codes_without_messages() {
        let api = ErrorDiagnostic::from_core(&CoreError::Api {
            service: "Anthropic",
            status: 429,
            message: r"C:\Users\taro\secret.db rate limit".into(),
        });
        assert_eq!(api.kind, ErrorKind::Api);
        assert_eq!(api.service, Some(ServiceName::Anthropic));
        assert_eq!(api.status, Some(429));

        let io = ErrorDiagnostic::from_core(&CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            r"C:\Users\taro\kiroscribe.db",
        )));
        assert_eq!(io.kind, ErrorKind::Io);
        assert_eq!(io.io_kind, Some(IoErrorKind::PermissionDenied));
    }

    #[test]
    fn log_file_names_round_trip() {
        let day = NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let name = file_name(day);
        assert_eq!(name, "kiroscribe-20261127.log");
        assert_eq!(day_of(&name), Some(day));
        assert_eq!(day_of("kiroscribe-20261127.txt"), None);
        assert_eq!(day_of("kiroscribe-20269999.log"), None);
        assert_eq!(day_of("other.log"), None);
    }

    /// 録音セッションの名前・状態・件数・時刻は、ログのファイルと提出の zip の両方に残る。
    /// 会議の検出の記録に書いた Start と Stop も、zip に残る。
    /// 利用者の名前を含むパスや未知のアプリ名は残らない。
    // [LOG-029][LOG-034][LOG-035][LOG-036][LOG-037][LOG-060][LOG-073][MTG-059]
    #[test]
    fn mic_diagnostics_survive_the_log_file_and_the_bundle() {
        use std::io::{Cursor, Read};

        use crate::browser_signals::{BrowserProcessSnap, BrowserView};
        use crate::debug_bundle::{
            build_bundle, BundleInput, Environment, LOG_DIR, MEETING_RECORD,
        };
        use crate::meeting_record::MeetingRecorder;
        use crate::meetings::{MicUser, Observation, Verdict};
        use crate::mic_store::{
            capture_report, CaptureSample, ConsentToken, MicChanges, MicConsent, MicEntry, MicStore,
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
        let browser = BrowserView {
            processes: vec![BrowserProcessSnap {
                exe: "chrome.exe".into(),
                pid: 1,
                started_at: "2026-12-02T00:00:00.000Z".into(),
                ended: false,
                hello_version: Some("0.5.2".into()),
                tabs: vec![],
            }],
        };
        let check = MeetingCheckFields {
            mic_in_use: vec![],
            verdict: Verdict::NoMicUse,
            app: None,
            phase: crate::meetings::PhaseName::Idle,
            phase_app: None,
            confirming_ms: None,
            store: Some(&current),
            now_ms: Some(1_700_000_000_000),
            changed_mics: &changed,
            changed_total,
            consent: Some(&consent),
            capture: Some(&capture),
            browser: Some(&browser),
            slack: Some(SlackLogFields {
                mode: "log",
                reason: None,
                line_kind: Some("huddleState"),
                line_at: Some("2026-12-02T00:00:00.000Z".into()),
                huddle_state: Some("idle".into()),
                room: Some("join"),
                slack_running_before_join: false,
            }),
            changed: true,
        };
        let payload = check.prepare();
        assert!(
            count_values(&payload.as_value()) > 64,
            "値の数が 64 を超える現実的な診断データにする"
        );

        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record(LogEvent::MeetingCheck(payload));
        let log_path = log.files()[0].clone();
        let written = fs::read_to_string(&log_path).unwrap();
        assert!(
            !written.contains("山田")
                && !written.contains("Users")
                && !written.contains("voicehost")
                && !written.contains("audacity"),
            "{written}"
        );
        let line: Value = serde_json::from_str(written.lines().next().unwrap()).unwrap();
        assert_eq!(line["v"], LINE_VERSION);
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
        assert!(names
            .iter()
            .any(|name| name.starts_with(&format!("{LOG_DIR}/"))));
        let mut archive = zip::ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut zipped_log = String::new();
        archive
            .by_name(
                names
                    .iter()
                    .find(|name| name.starts_with(&format!("{LOG_DIR}/")))
                    .unwrap(),
            )
            .unwrap()
            .read_to_string(&mut zipped_log)
            .unwrap();
        let zipped_line: Value = serde_json::from_str(zipped_log.lines().next().unwrap()).unwrap();
        assert_diagnostics(&zipped_line["fields"]);
        assert!(
            !zipped_log.contains("山田")
                && !zipped_log.contains("Users")
                && !zipped_log.contains("voicehost"),
            "{zipped_log}"
        );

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
        assert!(
            !record_text.contains("Program Files") && !record_text.contains("山田"),
            "{record_text}"
        );
    }

    fn assert_diagnostics(fields: &Value) {
        for key in ["hkcu", "hkcuNonPackaged", "hklm", "hklmNonPackaged"] {
            assert!(
                fields["micConsent"][key]
                    .as_str()
                    .is_some_and(|text| !text.is_empty()),
                "{key} が空: {fields}"
            );
        }
        assert!(fields["micStore"]["changedTotal"].as_u64().unwrap() > 8);
        let changed = fields["micStore"]["changed"].as_array().expect("changed");
        assert!(!changed.is_empty());
        assert!(
            changed.iter().any(|row| {
                row["name"] == "discord.exe"
                    && row["location"]
                        .as_str()
                        .is_some_and(|text| !text.is_empty())
                    && row["start"].as_str().is_some_and(|text| !text.is_empty())
                    && row["stop"].as_str().is_some_and(|text| !text.is_empty())
            }),
            "変わった記録の名前と時刻が残る: {}",
            fields["micStore"]["changed"]
        );
        let sessions = fields["captureSessions"]["sessions"]
            .as_array()
            .expect("sessions");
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
            row["name"]
                .as_str()
                .is_some_and(|name| name.ends_with(".exe") || name == "other")
                && row["start"].as_str().is_some_and(|start| !start.is_empty())
        }));
    }

    /// 調べるたびに変わる経過秒と、拡張機能の通知の時刻だけでは、ログに残る形は変わらない。
    /// 録音セッションの名前が変わったときは、残った形が変わる。
    // [LOG-042][LOG-065]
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
        let before = stable_fields(&fields);
        fields["confirmingMs"] = json!(999);
        fields["changed"] = json!(true);
        fields["micStore"]["entries"][0]["sinceStartSec"] = json!(50);
        fields["micStore"]["entries"][0]["sinceStopSec"] = json!(40);
        fields["browser"]["processes"][0]["tabs"][0]["frames"][0]["notifiedAtMs"] = json!(5_001);
        assert_eq!(stable_fields(&fields), before);
        fields["captureSessions"]["sessions"][0]["name"] = json!("other");
        let after = stable_fields(&fields);
        assert_ne!(after, before);
        assert_eq!(after["captureSessions"]["sessions"][0]["name"], "other");
    }

    /// 通知の時刻を除いても、同じフレームのほかの欄の変化は、残った形の変化になる。
    // [LOG-042][LOG-065]
    #[test]
    fn stable_fields_keep_browser_frame_fields() {
        let fields = json!({
            "browser": {
                "processes": [{
                    "tabs": [{ "frames": [{
                        "host": "meet.google.com",
                        "micCount": 1,
                        "connectionCount": 1,
                        "notifiedAtMs": 1
                    }] }]
                }]
            }
        });
        let before = stable_fields(&fields);
        for (key, value) in [
            ("host", json!("teams.microsoft.com")),
            ("micCount", json!(2)),
            ("connectionCount", json!(0)),
        ] {
            let mut changed = fields.clone();
            changed["browser"]["processes"][0]["tabs"][0]["frames"][0][key] = value;
            assert_ne!(stable_fields(&changed), before, "{key}");
        }
    }

    /// 録音開始の失敗は、操作と OS の番号だけを残し、装置のパスは残さない。
    // [LOG-053][LOG-060]
    #[test]
    fn recording_start_failure_keeps_the_audio_op_and_the_os_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-06T12:00:00+09:00");
        let err = CoreError::audio_with(
            r"自分の音声を開けません: C:\Users\taro\device",
            AudioOp::OpenMic,
            Some(5),
            None,
        );
        log.record_at(
            now,
            LogEvent::RecordingStartFailed {
                note_id: SafeNoteId::from_raw(r"C:\Users\taro\device"),
                auto: None,
                op: RecordingStartOp::LoadNote,
                diagnostic: ErrorDiagnostic::from_core(&err),
            },
        );
        let written = std::fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(written.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "recording.start_failed");
        assert_eq!(line["fields"]["kind"], "audio");
        assert_eq!(line["fields"]["audioOp"], "openMic");
        assert_eq!(line["fields"]["osError"], 5);
        assert_eq!(line["fields"]["noteId"], "invalid");
        assert!(line["fields"].get("audioErrorKind").is_none(), "{line}");
        assert!(!written.contains("taro"), "{written}");
        assert!(!written.contains("device"), "{written}");
    }

    /// cpal が分けたエラーは、種類と文末の OS の番号を残し、装置のパスは残さない。
    // [LOG-053][LOG-059][LOG-060]
    #[test]
    fn classified_audio_error_keeps_the_kind_and_the_os_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-06T12:00:00+09:00");
        let err = CoreError::audio_with(
            r"自分の音声を開けません: C:\Users\taro\mic is in use. (os error -2004287478)",
            AudioOp::OpenMic,
            Some(-2004287478),
            Some(AudioErrorKind::DeviceBusy),
        );
        let diagnostic = ErrorDiagnostic::from_core(&err);
        log.record_at(
            now,
            LogEvent::RecordingStartFailed {
                note_id: SafeNoteId::from_raw("note"),
                auto: None,
                op: crate::debug_log_schema::RecordingStartOp::StartSession,
                diagnostic,
            },
        );
        log.record_at(
            now,
            LogEvent::RecordingError {
                note_id: SafeNoteId::from_raw("note"),
                report: crate::recorder::RecordingErrorReport::from_diagnostic(
                    crate::recorder::RecordingErrorKind::MicLost,
                    Some(crate::transcript::Speaker::Me),
                    diagnostic,
                ),
            },
        );
        let written = std::fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "recording.start_failed");
        assert_eq!(lines[0]["fields"]["kind"], "audio");
        assert_eq!(lines[0]["fields"]["audioOp"], "openMic");
        assert_eq!(lines[0]["fields"]["audioErrorKind"], "deviceBusy");
        assert_eq!(lines[0]["fields"]["osError"], -2004287478);
        assert_eq!(lines[1]["event"], "recording.error");
        assert_eq!(lines[1]["fields"]["kind"], "micLost");
        assert_eq!(lines[1]["fields"]["cause"], "audio");
        assert_eq!(lines[1]["fields"]["audioErrorKind"], "deviceBusy");
        assert_eq!(lines[1]["fields"]["osError"], -2004287478);
        assert!(!written.contains("taro"), "{written}");
        assert!(!written.contains("in use"), "{written}");
        assert!(!written.contains("os error"), "{written}");
    }

    /// ストリームの作り直しは、畳む前の cpal の種類と OS の番号を残し、装置のパスは残さない。
    /// 既定の装置が変わったときは、cpal のエラーが無いのでこの二つを書かない。
    // [LOG-052][LOG-059][LOG-060]
    #[test]
    fn a_stream_rebuild_keeps_the_cpal_kind_and_the_os_error() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-06T12:00:00+09:00");
        log.record_at(
            now,
            LogEvent::RecordingStreamRebuilt {
                note_id: SafeNoteId::from_raw(r"C:\Users\taro\mic"),
                speaker: crate::transcript::Speaker::Me,
                reason: StreamRebuildReason::StreamError,
                ok: true,
                audio_error_kind: Some(AudioErrorKind::DeviceBusy),
                os_error: Some(-2004287478),
            },
        );
        log.record_at(
            now,
            LogEvent::RecordingStreamRebuilt {
                note_id: SafeNoteId::from_raw("note"),
                speaker: crate::transcript::Speaker::Them,
                reason: StreamRebuildReason::DefaultDeviceChanged,
                ok: true,
                audio_error_kind: None,
                os_error: None,
            },
        );
        let written = std::fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines[0]["event"], "recording.stream_rebuilt");
        assert_eq!(lines[0]["fields"]["speaker"], "me");
        assert_eq!(lines[0]["fields"]["reason"], "streamError");
        assert_eq!(lines[0]["fields"]["ok"], true);
        assert_eq!(lines[0]["fields"]["audioErrorKind"], "deviceBusy");
        assert_eq!(lines[0]["fields"]["osError"], -2004287478);
        assert_eq!(lines[0]["fields"]["noteId"], "invalid");
        assert_eq!(lines[1]["fields"]["reason"], "defaultDeviceChanged");
        assert!(
            lines[1]["fields"].get("audioErrorKind").is_none(),
            "{written}"
        );
        assert!(lines[1]["fields"].get("osError").is_none(), "{written}");
        assert!(!written.contains("taro"), "{written}");
        assert!(!written.contains("in use"), "{written}");
        assert!(!written.contains("os error"), "{written}");
    }

    // [TRY-004][LOG-059][LOG-060]
    #[test]
    fn tray_save_failure_logs_one_line_without_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let err = CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "test.db",
        ));
        log.record_at(
            at("2026-12-06T12:00:00+09:00"),
            LogEvent::TraySaveFailed {
                diagnostic: ErrorDiagnostic::from_core(&err),
            },
        );
        let text = fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        assert_eq!(text.lines().count(), 1);
        let line: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(line["event"], "settings.tray_save_failed");
        assert_eq!(line["level"], "error");
        assert_eq!(line["fields"]["kind"], "io");
        assert_eq!(line["fields"]["ioKind"], "permissionDenied");
        assert!(!text.contains("test.db"));
    }

    /// 録音中の入出力エラーは、入出力の種類を残し、パスは残さない。
    // [LOG-053][LOG-059][LOG-060]
    #[test]
    fn recording_error_keeps_the_io_kind() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-06T12:00:00+09:00");
        let err = CoreError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            r"C:\Users\taro\kiroscribe.db",
        ));
        log.record_at(
            now,
            LogEvent::RecordingError {
                note_id: SafeNoteId::from_raw(r"C:\Users\taro\kiroscribe.db"),
                report: crate::recorder::RecordingErrorReport::from_diagnostic(
                    crate::recorder::RecordingErrorKind::TranscriptSaveFailed,
                    None,
                    ErrorDiagnostic::from_core(&err),
                ),
            },
        );
        let written = std::fs::read_to_string(dir.path().join("kiroscribe-20261206.log")).unwrap();
        let line: serde_json::Value =
            serde_json::from_str(written.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "recording.error");
        assert_eq!(line["fields"]["kind"], "transcriptSaveFailed");
        assert_eq!(line["fields"]["cause"], "io");
        assert_eq!(line["fields"]["ioKind"], "permissionDenied");
        assert_eq!(line["fields"]["noteId"], "invalid");
        assert!(line["fields"].get("reason").is_none(), "{line}");
        assert!(!written.contains("taro"), "{written}");
        assert!(!written.contains("kiroscribe.db"), "{written}");
    }

    /// 仕上げ中の開始判定の保留と取り消し、および終了中の見送りは、定義済みの型付きの欄だけで記録する。
    // [LOG-045][LOG-047][LOG-059]
    #[test]
    fn deferred_auto_record_events_write_typed_fields_only() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = at("2026-12-07T12:00:00+09:00");
        log.record_at(
            now,
            LogEvent::MeetingAutoRecordDeferred {
                app: crate::meetings::MeetingApp::SlackHuddle,
            },
        );
        for reason in [
            DeferCancelReason::AutoRecordOff,
            DeferCancelReason::AutoRecordEnabled,
            DeferCancelReason::MeetingStarted,
            DeferCancelReason::MeetingEnded,
            DeferCancelReason::ManualRecordingStarted,
            DeferCancelReason::AppQuit,
            DeferCancelReason::AuthError,
        ] {
            log.record_at(
                now,
                LogEvent::MeetingAutoRecordDeferCancelled {
                    app: crate::meetings::MeetingApp::Zoom,
                    reason,
                },
            );
        }
        log.record_at(
            now,
            LogEvent::MeetingAutoRecordSkipped {
                app: crate::meetings::MeetingApp::Teams,
                reason: AutoRecordSkipReason::AppQuit,
                diagnostic: None,
            },
        );

        let written = std::fs::read_to_string(dir.path().join("kiroscribe-20261207.log")).unwrap();
        let lines: Vec<serde_json::Value> = written
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 9, "{written}");
        assert!(lines.iter().all(|line| {
            line["v"] == LINE_VERSION && line["level"] == "info" && line["source"] == "app"
        }));
        assert_eq!(lines[0]["event"], "meeting.auto_record.deferred");
        assert_eq!(
            lines[0]["fields"],
            serde_json::json!({ "app": "slackHuddle" })
        );
        let expected_reasons = [
            "autoRecordOff",
            "autoRecordEnabled",
            "meetingStarted",
            "meetingEnded",
            "manualRecordingStarted",
            "appQuit",
            "authError",
        ];
        for (index, reason) in expected_reasons.iter().enumerate() {
            let line = &lines[index + 1];
            assert_eq!(line["event"], "meeting.auto_record.defer_cancelled");
            assert_eq!(
                line["fields"],
                serde_json::json!({ "app": "zoom", "reason": reason })
            );
        }
        assert_eq!(lines[8]["event"], "meeting.auto_record.skipped");
        assert_eq!(
            lines[8]["fields"],
            serde_json::json!({ "app": "teams", "reason": "appQuit" })
        );
    }

    // [LOG-082]
    #[test]
    fn detect_os_reboot_covers_reboot_sleep_and_clock_jumps() {
        let t0 = 1_770_000_000_000_i64;
        // 稼働時間が巻き戻っていれば OS 再起動あり
        assert_eq!(
            detect_os_reboot(t0, Some(3_600_000), t0 + 120_000, Some(30_000)),
            Some(true)
        );
        // 起動直後にアプリ開始 -> 8 時間稼働 -> 再起動 -> 新しい起動から 3 分後にアプリ開始
        // （curr_up > prev_up だが起動時刻が前にずれており OS 再起動あり）
        assert_eq!(
            detect_os_reboot(t0, Some(120_000), t0 + 8 * 3_600_000, Some(180_000),),
            Some(true)
        );
        // 同一起動のまま再起動（スリープを挟んでも Windows の GetTickCount64 は壁時計と同様に増える）
        assert_eq!(
            detect_os_reboot(
                t0,
                Some(3_600_000),
                t0 + 2 * 3_600_000,
                Some(3_600_000 + 2 * 3_600_000),
            ),
            Some(false)
        );
        // 時計を手動で 1 時間進めただけでは OS 再起動と誤認しない
        assert_eq!(
            detect_os_reboot(
                t0,
                Some(10 * 3_600_000),
                t0 + 3_600_000,
                Some(10 * 3_600_000 + 60_000),
            ),
            Some(false)
        );
        // 時計が大きく戻された場合は判定不能
        assert_eq!(
            detect_os_reboot(t0, Some(3_600_000), t0 - 60_000, Some(3_660_000)),
            None
        );
        // 稼働時間が欠けていれば判定不能
        assert_eq!(detect_os_reboot(t0, None, t0 + 60_000, Some(60_000)), None);
        assert_eq!(detect_os_reboot(t0, Some(60_000), t0 + 60_000, None), None);
    }

    // [LOG-082]
    #[test]
    fn inspect_previous_session_reconstructs_exit_active_work_and_signals() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        assert_eq!(log.inspect_previous_session(), None);

        // 正常終了したセッション（ローカル時刻で日付またぎを確実に作る）
        let local_at = |y: i32, m: u32, d: u32, h: u32, min: u32, s: u32| {
            Local.with_ymd_and_hms(y, m, d, h, min, s).single().unwrap()
        };
        log.record_at(
            local_at(2026, 12, 9, 23, 50, 0),
            LogEvent::AppStarted {
                app_version: "0.5.9".into(),
                os: "Windows 11".into(),
                os_build: Some("26100.1".into()),
                arch: "x86_64",
                autostart: true,
            },
        );
        log.record_at(
            local_at(2026, 12, 9, 23, 55, 0),
            LogEvent::AppExit {
                reason: Some(ExitReason::TrayQuit),
            },
        );
        let clean = log.inspect_previous_session().unwrap();
        assert!(clean.ended_with_exit);
        assert!(clean.active_work.is_empty());
        assert_eq!(clean.last_event.as_deref(), Some("app.exit"));

        // 日付をまたいで enhance 実行中に終了記録なしで途絶えたセッション
        let t_start = local_at(2026, 12, 9, 23, 58, 0);
        log.record_at(
            t_start,
            LogEvent::AppStarted {
                app_version: "0.5.9".into(),
                os: "Windows 11".into(),
                os_build: Some("26100.1".into()),
                arch: "x86_64",
                autostart: false,
            },
        );
        let note_id = SafeNoteId::from_raw("11111111-1111-4111-8111-111111111111");
        log.record_at(
            local_at(2026, 12, 10, 0, 5, 0),
            LogEvent::AiStarted {
                kind: AiTaskKind::Enhance,
                note_id: note_id.clone(),
                model: "claude-opus-5-5".into(),
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 0, 5, 10),
            LogEvent::AppSessionEnding {
                phase: SessionEndPhase::Query,
                kind: SessionEndKind::Shutdown,
                logoff: false,
                close_app: false,
                critical: false,
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 0, 5, 11),
            LogEvent::AppSessionEnding {
                phase: SessionEndPhase::Cancelled,
                kind: SessionEndKind::Shutdown,
                logoff: false,
                close_app: false,
                critical: false,
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 0, 5, 20),
            LogEvent::AppPanic {
                origin: PanicOrigin::App,
                file: Some("src-tauri/src/ai.rs".into()),
                line: Some(204),
                col: Some(9),
                thread: PanicThreadKind::TokioWorker,
                active_work: vec![ActiveWorkKind::Enhance],
            },
        );
        assert_eq!(
            log.files().len(),
            2,
            "日付をまたいで 2 ファイルに分かれている"
        );
        // 書き込み途中で途切れた末尾行があっても、その手前の有効な行を読む
        std::fs::OpenOptions::new()
            .append(true)
            .open(dir.path().join("kiroscribe-20261210.log"))
            .unwrap()
            .write_all(b"{\"v\":2,\"event\":\"broken")
            .unwrap();

        let missing = log.inspect_previous_session().unwrap();
        assert!(!missing.ended_with_exit);
        assert_eq!(missing.prev_started_at, Some(format_time(&t_start)));
        assert_eq!(missing.last_event.as_deref(), Some("app.panic"));
        assert_eq!(missing.active_work, vec![ActiveWorkKind::Enhance]);
        assert!(missing.had_panic);
        assert!(
            !missing.had_session_ending,
            "cancelled された通知は false に戻る"
        );

        // Windows 更新の直前に app.exit を書いたあと、インストーラ起動失敗（update.install_failed）で継続した場合
        log.record_at(
            local_at(2026, 12, 10, 1, 0, 0),
            LogEvent::AppStarted {
                app_version: "0.5.9".into(),
                os: "Windows 11".into(),
                os_build: Some("26100.1".into()),
                arch: "x86_64",
                autostart: false,
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 1, 1, 0),
            LogEvent::UpdateInstalling {
                auto: true,
                from: "0.5.9".into(),
                to: "0.6.0".into(),
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 1, 1, 1),
            LogEvent::AppExit {
                reason: Some(ExitReason::Update),
            },
        );
        log.record_at(
            local_at(2026, 12, 10, 1, 1, 2),
            LogEvent::UpdateInstallFailed {
                current: "0.5.9".into(),
                version: None,
                auto: true,
                kind: UpdateFailureKind::Other,
                cause: UpdateFailureCause::Io,
                status: None,
                io_kind: Some(crate::error::IoErrorKind::PermissionDenied),
                os_error: Some(5),
            },
        );
        let after_failed_update = log.inspect_previous_session().unwrap();
        assert!(
            !after_failed_update.ended_with_exit,
            "update.install_failed の後は終了済み扱いを戻す"
        );
        assert!(!after_failed_update.ended_with_update_installing);
    }

    // [LOG-082]
    #[test]
    fn previous_exit_missing_omits_unknown_os_reboot() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.record_at(
            at("2026-12-10T15:00:00+09:00"),
            LogEvent::AppPreviousExitMissing {
                prev_started_at: Some("2026-12-10T07:43:00+09:00".into()),
                last_event: None,
                last_event_at: None,
                active_work: Vec::new(),
                os_rebooted: None,
                had_panic: false,
                had_session_ending: false,
                version_changed: None,
            },
        );

        let entries = lines(&log.files()[0]);
        assert_eq!(entries[0].event, "app.previous_exit_missing");
        assert_eq!(entries[0].fields.get("osRebooted"), None);
        assert_eq!(entries[0].fields.get("versionChanged"), None);
    }

    // [LOG-081]
    #[test]
    fn record_panic_writes_without_deadlock_even_when_locked_or_poisoned() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let now = Local
            .with_ymd_and_hms(2026, 12, 10, 15, 0, 0)
            .single()
            .unwrap();
        let event = LogEvent::AppPanic {
            origin: PanicOrigin::App,
            file: Some("src-tauri/src/ai.rs".into()),
            line: Some(10),
            col: Some(2),
            thread: PanicThreadKind::TokioWorker,
            active_work: vec![ActiveWorkKind::Enhance],
        };

        assert!(log.record_panic_at(now, event.clone()));
        let text = std::fs::read_to_string(dir.path().join("kiroscribe-20261210.log")).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["event"], "app.panic");
        assert_eq!(line["level"], "error");
        assert_eq!(line["fields"]["file"], "src-tauri/src/ai.rs");

        // ロックを保持したまま別の呼び出しが来てもデッドロックせず false で戻る
        let held = log.inner.writer.lock().unwrap();
        assert!(!log.record_panic_at(now, event.clone()));
        drop(held);

        // ロックが毒化されていても回復して書き込める
        let log_for_poison = log.clone();
        let _ = std::thread::spawn(move || {
            let _guard = log_for_poison.inner.writer.lock().unwrap();
            panic!("poison test");
        })
        .join();
        assert!(log.record_panic_at(now, event));
        let text = std::fs::read_to_string(dir.path().join("kiroscribe-20261210.log")).unwrap();
        assert_eq!(text.lines().count(), 2);
    }

    // [LOG-081]
    #[test]
    fn record_panic_writes_the_panic_line_at_the_current_time() {
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();

        let before = now_ms();
        assert!(log.record_panic(LogEvent::AppPanic {
            origin: PanicOrigin::App,
            file: None,
            line: None,
            col: None,
            thread: PanicThreadKind::Main,
            active_work: Vec::new(),
        }));
        let after = now_ms();

        let files = log.files();
        assert_eq!(files.len(), 1);
        let entries = lines(&files[0]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].event, "app.panic");
        let written = DateTime::parse_from_rfc3339(&entries[0].at)
            .unwrap()
            .timestamp_millis();
        assert!((before..=after).contains(&written), "{written}");
    }

    // [SEC-014][LOG-062]
    #[test]
    fn sanitize_text_and_os_description_are_idempotent_at_truncation_boundary() {
        let raw_text = format!("{}sk- end", " ".repeat(MAX_TEXT_CHARS - 3));
        let once_text = sanitize_text(&raw_text);
        assert!(once_text.ends_with("sk-…"), "{once_text}");
        assert_eq!(sanitize_text(&once_text), once_text);

        let raw_os = format!("{} sk- extra", "x".repeat(96));
        let once_os = sanitize_os_description(&raw_os);
        assert!(once_os.ends_with("sk-…"), "{once_os}");
        assert_eq!(sanitize_os_description(&once_os), once_os);
    }
}
