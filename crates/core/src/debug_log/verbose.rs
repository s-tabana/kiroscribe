use super::{DebugLog, LogEvent, Writer, VERBOSE_MS};
use crate::error::Result;
use crate::time::Moment;
use crate::Database;
use chrono::{DateTime, Local};

const UNTIL_KEY: &str = "debugVerboseUntil";
const REMAINING_KEY: &str = "debugVerboseRemaining";

pub(super) struct Verbose {
    pub(super) end: Moment,
}

impl Verbose {
    fn new(until: i64, remaining: i64, now: Moment) -> Self {
        // 停止中の経過は保存した期限と起動時の時刻で求める。
        let budget = remaining.clamp(0, VERBOSE_MS);
        Self {
            end: now.offset(until.saturating_sub(now.wall_ms).min(budget)),
        }
    }

    pub(super) fn deadline(&self, now: Moment) -> i64 {
        self.end.wall_at(now)
    }
}

/// 期限は単独でも読めるようにする。残り時間には、対応する期限も付ける。
/// 別の版で期限だけが更新された場合、古い残り時間は引き継がない。
fn save(db: &Database, times: Option<(i64, i64)>) -> Result<()> {
    let tx = db.conn().unchecked_transaction()?;
    if let Some((until, remaining)) = times {
        db.set_value(UNTIL_KEY, &until.to_string())?;
        db.set_value(REMAINING_KEY, &format!("{until}:{remaining}"))?;
    } else {
        db.delete_value(UNTIL_KEY)?;
        db.delete_value(REMAINING_KEY)?;
    }
    tx.commit()?;
    Ok(())
}

impl DebugLog {
    /// データベース、ログの順にロックして、保存に成功したときだけ切り替える。
    pub fn set_verbose(&self, db: &Database, enabled: bool) -> Result<()> {
        self.set_verbose_at(db, enabled, self.clock)
    }

    fn set_verbose_at(
        &self,
        db: &Database,
        enabled: bool,
        clock: impl FnOnce() -> Moment,
    ) -> Result<()> {
        let mut writer = self.writer();
        let now = clock();
        let until = enabled.then_some(now.wall_ms + VERBOSE_MS);
        save(db, until.map(|end| (end, VERBOSE_MS)))?;
        writer.verbose = until.map(|end| Verbose::new(end, VERBOSE_MS, now));
        writer.expired = None;
        let event = if enabled {
            LogEvent::LogVerboseStarted { until_ms: until }
        } else {
            LogEvent::LogVerboseStopped
        };
        self.write_event(&mut writer, at_ms(now.wall_ms), now, event);
        Ok(())
    }

    /// 起動時に期限を復元し、停止中の経過時間を反映する。
    pub fn restore_verbose(&self, db: &Database, now: Moment) -> Result<()> {
        let mut writer = self.writer();
        let saved = db.get_value(UNTIL_KEY)?;
        let extra = db.get_value(REMAINING_KEY)?;
        writer.verbose = saved
            .as_deref()
            .and_then(|v| v.parse::<i64>().ok())
            .map(|until| {
                let remaining = extra
                    .as_deref()
                    .and_then(|value| value.split_once(':'))
                    .filter(|(end, _)| end.parse::<i64>() == Ok(until))
                    .and_then(|(_, ms)| ms.parse::<i64>().ok())
                    .unwrap_or(VERBOSE_MS);
                Verbose::new(until, remaining, now)
            });
        writer.expired = None;
        if saved.is_some() || extra.is_some() {
            self.checkpoint(&mut writer, db, now)?;
        }
        Ok(())
    }

    /// 通常はオフなので、保存や期限切れの処理が不要ならデータベースをロックしない。
    pub fn needs_verbose_checkpoint(&self) -> bool {
        let writer = self.writer();
        writer.verbose.is_some() || writer.expired.is_some()
    }

    /// 定期確認の時点で残っている時間を保存する。
    pub fn checkpoint_verbose(&self, db: &Database) -> Result<()> {
        self.checkpoint_verbose_with(db, self.clock)
    }

    fn checkpoint_verbose_with(&self, db: &Database, clock: impl FnOnce() -> Moment) -> Result<()> {
        let mut writer = self.writer();
        if writer.verbose.is_some() || writer.expired.is_some() {
            self.checkpoint(&mut writer, db, clock())?;
        }
        Ok(())
    }

    fn checkpoint(&self, writer: &mut Writer, db: &Database, now: Moment) -> Result<()> {
        self.expire_verbose(writer, at_ms(now.wall_ms), now);
        let times = writer.verbose.as_ref().map(|timer| {
            let until = timer.deadline(now);
            (until, timer.end.since(now))
        });
        save(db, times)?;
        writer.expired = None;
        Ok(())
    }

    /// ログを書いた後、別スレッドで期限を消す。再度オンにした場合は何もしない。
    pub fn clear_expired(&self, db: &Database) -> Result<()> {
        let mut writer = self.writer();
        if writer.expired.is_some() {
            save(db, None)?;
            writer.expired = None;
        }
        Ok(())
    }

    /// 指定時刻でログを検証するときの期限を設定する。
    pub fn set_verbose_until(&self, until_ms: Option<i64>) {
        let mut writer = self.writer();
        writer.verbose = until_ms.map(|until| Verbose {
            end: Moment::simulated(until, until),
        });
        writer.expired = None;
    }

    /// 指定時刻に期限切れかどうかを確認し、有効な期限だけを返す。
    pub fn verbose_until(&self, now: Moment) -> Option<i64> {
        self.deadline_at(&mut self.writer(), now)
    }

    /// ロックを取得してから時計を読み、表示用の期限を返す。
    pub fn current_verbose_until(&self) -> Option<i64> {
        let mut writer = self.writer();
        self.deadline_at(&mut writer, (self.clock)())
    }

    fn deadline_at(&self, writer: &mut Writer, now: Moment) -> Option<i64> {
        self.expire_verbose(writer, at_ms(now.wall_ms), now);
        writer.verbose.as_ref().map(|timer| timer.deadline(now))
    }
}

pub(super) fn at_ms(now: i64) -> DateTime<Local> {
    DateTime::from_timestamp_millis(now)
        .unwrap_or_default()
        .with_timezone(&Local)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> Moment {
        Moment::simulated(ms, ms)
    }

    const START: i64 = 1_800_000_000_000;

    // [LOG-067][LOG-068]
    #[test]
    fn periodic_checkpoint_saves_remaining_time_after_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let start = START;
        log.set_verbose_at(&db, true, || at(start)).unwrap();
        // 先に半日後を観測し、定期保存時に時計が戻るようにする。
        log.verbose_until(at(start + VERBOSE_MS / 2));
        assert!(log.needs_verbose_checkpoint());
        log.checkpoint_verbose_with(&db, || Moment::simulated(start, start + VERBOSE_MS / 2))
            .unwrap();
        let until = db.get_value(UNTIL_KEY).unwrap().unwrap();
        assert_eq!(
            db.get_value(REMAINING_KEY).unwrap().unwrap(),
            format!("{until}:{}", VERBOSE_MS / 2)
        );
    }

    // [LOG-068]
    #[test]
    fn verbose_restart_preserves_remaining_and_counts_time_while_closed() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let until = START + VERBOSE_MS;
        log.set_verbose_at(&db, true, || at(START)).unwrap();
        let mid = START + VERBOSE_MS / 2;
        log.verbose_until(at(mid));
        log.checkpoint(&mut log.writer(), &db, Moment::simulated(mid - 30_000, mid))
            .unwrap();
        let adjusted = until - 30_000;
        assert_eq!(
            db.get_value(UNTIL_KEY).unwrap().unwrap(),
            adjusted.to_string()
        );
        assert_eq!(
            db.get_value(REMAINING_KEY).unwrap().unwrap(),
            format!("{adjusted}:{}", VERBOSE_MS / 2)
        );

        let restarted = DebugLog::open(dir.path()).unwrap();
        let earlier = mid - 630_000;
        restarted.restore_verbose(&db, at(earlier)).unwrap();
        let end = earlier + VERBOSE_MS / 2;
        assert_eq!(restarted.verbose_until(at(earlier)), Some(end));

        let later = DebugLog::open(dir.path()).unwrap();
        later.restore_verbose(&db, at(earlier + 3_600_000)).unwrap();
        assert_eq!(later.verbose_until(at(end - 1)), Some(end));
        later.checkpoint(&mut later.writer(), &db, at(end)).unwrap();
        assert_eq!(later.verbose_until(at(end)), None);
        assert_eq!(db.get_value(UNTIL_KEY).unwrap(), None);
        assert_eq!(db.get_value(REMAINING_KEY).unwrap(), None);
    }

    // [LOG-068]
    #[test]
    fn verbose_legacy_deadline_is_capped_and_ignores_stale_remaining() {
        let db = Database::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let end = START + VERBOSE_MS;
        db.set_value(UNTIL_KEY, &(end + 600_000).to_string())
            .unwrap();
        log.restore_verbose(&db, at(START)).unwrap();
        assert_eq!(log.verbose_until(at(START)), Some(end));
        assert_eq!(log.verbose_until(at(end)), None);

        db.set_value(UNTIL_KEY, &(end + 1000).to_string()).unwrap();
        db.set_value(REMAINING_KEY, &format!("{end}:1")).unwrap();
        log.restore_verbose(&db, at(end)).unwrap();
        assert_eq!(log.verbose_until(at(end)), Some(end + 1000));
        db.delete_value(UNTIL_KEY).unwrap();
        log.restore_verbose(&db, at(end)).unwrap();
        assert_eq!(log.verbose_until(at(end)), None);
        assert_eq!(db.get_value(REMAINING_KEY).unwrap(), None);
    }

    // [LOG-068]
    #[test]
    fn verbose_cleanup_keeps_a_new_setting_and_failed_writes_roll_back() {
        let db = Database::open_in_memory().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.set_verbose_until(Some(START));
        assert_eq!(log.verbose_until(at(START)), None);
        log.set_verbose_at(&db, true, || at(START)).unwrap();
        let deadline = db.get_value(UNTIL_KEY).unwrap().unwrap();
        log.clear_expired(&db).unwrap();
        assert_eq!(db.get_value(UNTIL_KEY).unwrap().as_ref(), Some(&deadline));
        db.conn()
            .execute_batch(
                "CREATE TRIGGER reject_remaining BEFORE DELETE ON settings
             WHEN OLD.key = 'debugVerboseRemaining' BEGIN SELECT RAISE(FAIL, 'test'); END;",
            )
            .unwrap();
        assert!(log.set_verbose_at(&db, false, || at(START)).is_err());
        assert_eq!(db.get_value(UNTIL_KEY).unwrap().as_ref(), Some(&deadline));
        assert_eq!(
            log.verbose_until(at(START)),
            Some(deadline.parse().unwrap())
        );
        db.conn()
            .execute_batch("DROP TRIGGER reject_remaining")
            .unwrap();
        log.set_verbose_at(&db, false, || at(START)).unwrap();
        assert_eq!(log.verbose_until(at(START)), None);
        assert_eq!(db.get_value(REMAINING_KEY).unwrap(), None);
    }

    // [LOG-067]
    #[test]
    fn restored_clock_keeps_verbose_for_one_day() {
        for back in [9 * 3_600_000, 600_000, VERBOSE_MS] {
            let db = Database::open_in_memory().unwrap();
            let dir = tempfile::tempdir().unwrap();
            let log = DebugLog::open(dir.path()).unwrap();
            log.set_verbose_at(&db, true, || at(START)).unwrap();
            for elapsed in [3_600_000, 3_660_000, VERBOSE_MS - 1, VERBOSE_MS] {
                let wall = START + elapsed - if elapsed == 3_600_000 { back } else { 0 };
                let now = Moment::simulated(wall, START + elapsed);
                assert_eq!(
                    log.verbose_until(now),
                    (elapsed < VERBOSE_MS).then_some(wall + VERBOSE_MS - elapsed)
                );
            }
        }
    }

    // [LOG-067]
    #[test]
    fn a_small_clock_change_updates_the_display_and_saved_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        let end = START + VERBOSE_MS;
        log.set_verbose_at(&db, true, || at(START)).unwrap();
        let now = Moment::simulated(end + 6, end - 10);
        assert_eq!(log.verbose_until(now), Some(end + 16));
        log.checkpoint_verbose_with(&db, || now).unwrap();
        assert_eq!(
            db.get_value(REMAINING_KEY).unwrap(),
            Some(format!("{}:10", end + 16))
        );
        log.restore_verbose(&db, now.offset(1)).unwrap();
        assert_eq!(log.verbose_until(now.offset(9)), Some(end + 16));
        assert_eq!(log.verbose_until(now.offset(10)), None);
    }

    // [LOG-068]
    #[test]
    fn public_checkpoint_restores_missing_remaining_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open_with_clock(dir.path(), || at(START)).unwrap();
        assert_eq!(log.current_verbose_until(), None);
        log.set_verbose(&db, true).unwrap();
        let until = START + VERBOSE_MS;
        assert_eq!(log.current_verbose_until(), Some(until));
        db.delete_value(REMAINING_KEY).unwrap();
        log.checkpoint_verbose(&db).unwrap();
        assert_eq!(db.get_value(UNTIL_KEY).unwrap(), Some(until.to_string()));
        assert_eq!(
            db.get_value(REMAINING_KEY).unwrap(),
            Some(format!("{until}:{VERBOSE_MS}"))
        );
    }

    // [LOG-068]
    #[test]
    fn checkpoint_is_needed_only_while_on_or_expiry_is_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        assert!(!log.needs_verbose_checkpoint());
        log.set_verbose_at(&db, true, || at(START)).unwrap();
        assert!(log.needs_verbose_checkpoint());
        // 期限を過ぎた後は、保存した期限を消すまで定期確認が必要になる。
        log.verbose_until(at(START + VERBOSE_MS));
        assert!(log.needs_verbose_checkpoint());
        log.clear_expired(&db).unwrap();
        assert!(!log.needs_verbose_checkpoint());
    }

    // [LOG-068]
    #[test]
    fn periodic_checkpoint_deletes_the_saved_deadline_after_expiry() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let log = DebugLog::open(dir.path()).unwrap();
        log.set_verbose_at(&db, true, || at(START)).unwrap();
        log.verbose_until(at(START + VERBOSE_MS));
        log.checkpoint_verbose_with(&db, || at(START + VERBOSE_MS))
            .unwrap();
        assert_eq!(db.get_value(UNTIL_KEY).unwrap(), None);
        assert_eq!(db.get_value(REMAINING_KEY).unwrap(), None);
        assert!(!log.needs_verbose_checkpoint());
    }
}
