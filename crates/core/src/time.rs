use std::time::{SystemTime, UNIX_EPOCH};

/// 現在時刻（UNIX エポックからのミリ秒）。
pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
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
    let mut time = crate::recording_check::RecordingTime::start(10_000);
    assert_eq!(time.elapsed_ms(13_000), 3_000);
    time.pause(8_000);
    assert_eq!(time.elapsed_ms(10_000), 3_000);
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
