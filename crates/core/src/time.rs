use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// 現在時刻（UNIX エポックからのミリ秒）。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 同じ時点の記録用の時刻と、経過時間を測る単調時計の値。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    pub wall_ms: i64,
    pub(crate) ticks: i64,
}

impl Moment {
    pub fn now() -> Self {
        static START: OnceLock<(Instant, i64)> = OnceLock::new();
        let (origin, base) = START.get_or_init(|| (Instant::now(), now_ms()));
        Self { wall_ms: now_ms(), ticks: base + origin.elapsed().as_millis() as i64 }
    }

    /// 合成した時計での検証と、記録した時刻での再生に使う。
    pub fn simulated(wall_ms: i64, ticks: i64) -> Self {
        Self { wall_ms, ticks }
    }

    pub fn since(self, start: Self) -> i64 {
        self.ticks.saturating_sub(start.ticks)
    }

    pub fn offset(self, ms: i64) -> Self {
        Self { wall_ms: self.wall_ms.saturating_add(ms), ticks: self.ticks.saturating_add(ms) }
    }

    /// 時計の読み取りと丸めの差で、表示や通知の起点が毎回変わるのを防ぐ。
    pub fn wall_at(self, now: Self) -> i64 {
        let projected = now.wall_ms.saturating_sub(now.since(self));
        if projected.abs_diff(self.wall_ms) <= 16 { self.wall_ms } else { projected }
    }
}

/// 取り込み開始時の PC の時刻に、音源ごとの経過時間を加える。
#[derive(Default)]
pub(crate) struct CaptureClock {
    origin: Option<Moment>,
}

impl CaptureClock {
    pub(crate) fn observe(&mut self, now: Moment) -> i64 {
        let start = *self.origin.get_or_insert(now);
        start.wall_ms.saturating_add(now.since(start))
    }

    pub(crate) fn speech_end(&self, end: i64) -> Moment {
        let start = self.origin.expect("音声の取り込み開始後に発話を確定する");
        start.offset(end - start.wall_ms)
    }
}

// [REC-023]
#[test]
fn a_five_second_rollback_keeps_three_recorded_seconds() {
    let mut time = crate::recording_check::RecordingTime::start(Moment::simulated(10_000, 0));
    assert_eq!(time.elapsed_ms(Moment::simulated(13_000, 3_000)), 3_000);
    time.pause(Moment::simulated(8_000, 3_000));
    assert_eq!(time.elapsed_ms(Moment::simulated(10_000, 5_000)), 3_000);
}

// [TRN-006]
#[test]
fn capture_clock_counts_subsecond_rollbacks() {
    let mut clock = CaptureClock::default();
    assert_eq!(clock.observe(Moment::simulated(10_000, 0)), 10_000);
    assert_eq!(clock.observe(Moment::simulated(9_000, 0)), 10_000);
    assert_eq!(clock.observe(Moment::simulated(8_999, 0)), 10_000);
    assert_eq!(clock.observe(Moment::simulated(9_249, 250)), 10_250);
}
