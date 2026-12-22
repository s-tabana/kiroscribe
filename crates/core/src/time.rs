use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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

fn read_pair(
    mut instant: impl FnMut() -> Instant,
    mut wall: impl FnMut() -> i64,
) -> (Instant, i64) {
    let mut retries = 0;
    loop {
        let before = instant();
        let ms = wall();
        let after = instant();
        if after.duration_since(before) <= Duration::from_millis(16) || retries == 3 {
            return (after, ms);
        }
        retries += 1;
    }
}

impl Moment {
    pub fn now() -> Self {
        static START: OnceLock<(Instant, i64)> = OnceLock::new();
        let (origin, base) = START.get_or_init(|| read_pair(Instant::now, now_ms));
        let (instant, wall_ms) = read_pair(Instant::now, now_ms);
        Self {
            wall_ms,
            ticks: base + instant.duration_since(*origin).as_millis() as i64,
        }
    }

    /// 合成した時計での検証と、記録した時刻での再生に使う。
    pub fn simulated(wall_ms: i64, ticks: i64) -> Self {
        Self { wall_ms, ticks }
    }

    pub fn since(self, start: Self) -> i64 {
        self.ticks.saturating_sub(start.ticks)
    }

    pub fn offset(self, ms: i64) -> Self {
        Self {
            wall_ms: self.wall_ms.saturating_add(ms),
            ticks: self.ticks.saturating_add(ms),
        }
    }

    /// 現在の PC の時刻を基準に、単調時計の差を反映する。
    pub fn wall_at(self, now: Self) -> i64 {
        now.wall_ms.saturating_add(self.since(now))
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
fn monotonic_ticks_start_at_wall_time() {
    // 単調時計の起点を初期化し、2 ミリ秒待ってから時刻を比べる。
    Moment::now();
    std::thread::sleep(Duration::from_millis(2));
    let now = Moment::now();
    assert!(now.ticks.abs_diff(now.wall_ms) < 1_000);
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

// [TRN-006]
#[test]
fn interrupted_clock_reads_retry_at_most_three_times() {
    let start = Instant::now();
    let instant = |ms| start + Duration::from_millis(ms);
    for (delays, expected, reads) in [
        (vec![0, 16], 16, 1),
        (vec![0, 600_000, 600_001, 600_001], 600_001, 2),
        (vec![0, 17, 20, 37, 40, 57, 60, 77], 77, 4),
    ] {
        let mut times = delays.into_iter();
        let mut wall = 0;
        let pair = read_pair(
            || instant(times.next().unwrap()),
            || {
                wall += 1;
                wall
            },
        );
        assert_eq!(pair, (instant(expected), reads));
        assert_eq!(times.next(), None);
    }
}
