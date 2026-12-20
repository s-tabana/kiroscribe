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
    ticks: i64,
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

/// PC の時計で測る経過時間。時計が戻った区間だけを 0 ミリ秒として数える。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Elapsed {
    since_ms: i64,
    last_ms: i64,
}

impl Elapsed {
    pub fn new(now: i64) -> Self {
        Self { since_ms: now, last_ms: now }
    }

    /// 現在の時計に合わせた起点。記録用の時刻には使わない。
    pub fn since_ms(&self) -> i64 {
        self.since_ms
    }

    pub fn observe(&mut self, now: i64) -> i64 {
        if now < self.last_ms {
            let elapsed = self.last_ms.saturating_sub(self.since_ms);
            self.since_ms = now.saturating_sub(elapsed);
        }
        self.last_ms = now;
        now.saturating_sub(self.since_ms)
    }
}

/// 録音開始時の時計を基準に、時計が戻った分だけ取り込み時刻を補正する。
/// 一時停止や音源の切り替えをまたいで同じ基準を保つ。
#[derive(Default)]
pub(crate) struct CaptureClock {
    origin: Option<(i64, Elapsed)>,
}

impl CaptureClock {
    pub(crate) fn observe(&mut self, now: i64) -> i64 {
        let (start, elapsed) = self.origin.get_or_insert_with(|| (now, Elapsed::new(now)));
        start.saturating_add(elapsed.observe(now))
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
    assert_eq!(clock.observe(10_000), 10_000);
    assert_eq!(clock.observe(9_000), 10_000);
    assert_eq!(clock.observe(8_999), 10_000);
    assert_eq!(clock.observe(9_249), 10_250);
}
