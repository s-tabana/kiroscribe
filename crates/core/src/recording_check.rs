//! 長い録音で、会議がまだ続いているかを確かめる（会議が終わったのに録音が続くのを防ぐ）。
//!
//! 録音が 1 時間を超えたら、5 分ごとに確かめる。会議の検出が消えている、または自分と相手の両方が
//! 10 分間話していなければ、利用者に「会議は終わりましたか？」と聞く。2 分たっても答えがなければ、
//! 録音を止める。「続ける」と答えたら、次に確かめるのは 30 分後。
//!
//! ここでは判定だけを行う（OS にも画面にも依存しないのでテストできる）。録音を止める・知らせるのはアプリの側。

use crate::time::Moment;

/// 自分と相手のうち最後の発話からの経過時間。
pub struct Silence {
    quiet: Moment,
}

impl Silence {
    pub fn new(now: Moment) -> Self {
        Self { quiet: now }
    }

    pub fn speech(&mut self, ended_at: Moment) {
        if ended_at.since(self.quiet) > 0 {
            self.quiet = ended_at;
        }
    }

    pub fn quiet_ms(&self, now: Moment) -> i64 {
        now.since(self.quiet)
    }
}

/// 一時停止を除いた録音時間。
pub struct RecordingTime {
    pub elapsed_before_ms: i64,
    running: Option<Moment>,
}

impl RecordingTime {
    pub fn start(now: Moment) -> Self {
        Self {
            elapsed_before_ms: 0,
            running: Some(now),
        }
    }

    pub fn running_since(&self, now: Moment) -> Option<i64> {
        self.running.map(|start| start.wall_at(now))
    }

    pub fn elapsed_ms(&mut self, now: Moment) -> i64 {
        self.elapsed_before_ms + self.running.map_or(0, |start| now.since(start))
    }

    pub fn pause(&mut self, now: Moment) {
        self.elapsed_before_ms = self.elapsed_ms(now);
        self.running = None;
    }

    pub fn resume(&mut self, now: Moment) {
        self.running.get_or_insert(now);
    }
}

/// 確かめる時間の決まり（ミリ秒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckTiming {
    /// 録音を始めてから（一時停止を除く）、最初に確かめるまで
    pub first_check_ms: i64,
    /// 確かめる間隔
    pub interval_ms: i64,
    /// 両方が話していないと、会議が終わったとみなすまでの時間
    pub silence_ms: i64,
    /// 確認を出してから、答えがなければ止めるまで
    pub answer_ms: i64,
    /// 「続ける」と答えてから、次に確かめるまで
    pub snooze_ms: i64,
}

impl Default for CheckTiming {
    fn default() -> Self {
        Self {
            first_check_ms: 60 * 60_000,
            interval_ms: 5 * 60_000,
            silence_ms: 10 * 60_000,
            answer_ms: 2 * 60_000,
            snooze_ms: 30 * 60_000,
        }
    }
}

/// 確かめるときの録音の様子。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Signals {
    /// 一時停止していた時間を除いた録音の時間
    pub elapsed_ms: i64,
    pub paused: bool,
    /// いま会議が検出されているか（開始を確定してから、終了を確定するまで）
    pub meeting_detected: bool,
    /// 自分と相手のどちらかが最後に話してからの時間（再開した時点も、話したものとして数える）
    pub quiet_ms: i64,
}

/// 会議が終わったとみなす理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndSign {
    /// 録音の間に検出していた会議が、いまは検出されていない
    MeetingGone,
    /// 両方が長く話していない
    Silence,
}

/// 確かめた結果、アプリがすること。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckAction {
    /// 確認を出す
    Ask(EndSign),
    /// 答えがないので、録音を止める
    Stop(EndSign),
    /// 答えはないが、会議が続いている様子に戻ったので、確認を取り下げる
    Withdraw,
}

/// 録音 1 回ぶんの、確かめの状態。
#[derive(Debug, Clone)]
pub struct RecordingCheck {
    timing: CheckTiming,
    /// 次に確かめる録音の時間（一時停止を除く）
    next_check_ms: i64,
    /// 確認を出した時点。
    question: Option<Moment>,
    /// この録音の間に会議を検出したか
    meeting_seen: bool,
}

impl Default for RecordingCheck {
    fn default() -> Self {
        Self::new(CheckTiming::default())
    }
}

impl RecordingCheck {
    pub fn new(timing: CheckTiming) -> Self {
        Self {
            timing,
            next_check_ms: timing.first_check_ms,
            question: None,
            meeting_seen: false,
        }
    }

    pub fn timing(&self) -> CheckTiming {
        self.timing
    }

    /// 最初に取得した UNIX 時刻を基準に単調時計で期限を計算し、回答の照合に使う。
    pub fn deadline(&self) -> Option<i64> {
        self.question
            .map(|asked| asked.ticks + self.timing.answer_ms)
    }

    /// 確認画面を開いた時点で、回答を待つ残り時間。照合用の期限は変更しない。
    pub fn remaining_ms(&mut self, now: Moment) -> Option<i64> {
        let wait = self.question?;
        Some((self.timing.answer_ms - now.since(wait).max(0)).max(0))
    }

    fn end_sign(&self, signals: &Signals) -> Option<EndSign> {
        if self.meeting_seen && !signals.meeting_detected {
            Some(EndSign::MeetingGone)
        } else if signals.quiet_ms >= self.timing.silence_ms {
            Some(EndSign::Silence)
        } else {
            None
        }
    }

    /// 録音の様子を受けて 1 回ぶん進める。録音の間は、数秒ごとに呼ぶ。
    pub fn tick(&mut self, signals: &Signals, now: Moment) -> Option<CheckAction> {
        if signals.meeting_detected {
            self.meeting_seen = true;
        }
        let sign = self.end_sign(signals);
        if let Some(wait) = self.question {
            if now.since(wait) < self.timing.answer_ms {
                return None;
            }
            self.question = None;
            return match sign {
                Some(sign) => Some(CheckAction::Stop(sign)),
                None => {
                    self.next_check_ms = signals.elapsed_ms + self.timing.interval_ms;
                    Some(CheckAction::Withdraw)
                }
            };
        }
        if signals.paused || signals.elapsed_ms < self.next_check_ms {
            return None;
        }
        match sign {
            Some(sign) => {
                self.question = Some(now);
                Some(CheckAction::Ask(sign))
            }
            None => {
                self.next_check_ms = signals.elapsed_ms + self.timing.interval_ms;
                None
            }
        }
    }

    /// 利用者が「続ける」と答えた。`elapsed_ms` は、そのときの録音の時間（一時停止を除く）。
    pub fn keep(&mut self, elapsed_ms: i64) {
        self.question = None;
        self.next_check_ms = elapsed_ms + self.timing.snooze_ms;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(wall: i64, real: i64) -> Moment {
        Moment::simulated(wall, real)
    }

    fn at(ms: i64) -> Moment {
        sample(ms, ms)
    }

    const MIN: i64 = 60_000;
    const T0: i64 = 1_700_000_000_000;

    fn signals(elapsed_min: i64, meeting_detected: bool, quiet_min: i64) -> Signals {
        Signals {
            elapsed_ms: elapsed_min * MIN,
            paused: false,
            meeting_detected,
            quiet_ms: quiet_min * MIN,
        }
    }

    /// 経過時間と時刻を同じだけ進めながら、1 分ごとに呼ぶ。最初に何かが起きた分と、その結果を返す。
    fn run(
        check: &mut RecordingCheck,
        from_min: i64,
        to_min: i64,
        at: impl Fn(i64) -> Signals,
    ) -> Option<(i64, CheckAction)> {
        (from_min..=to_min).find_map(|minute| {
            check
                .tick(&at(minute), sample(T0 + minute * MIN, T0 + minute * MIN))
                .map(|action| (minute, action))
        })
    }

    /// 時間の値は、設定では変えない決まった値。
    // [REC-023][REC-024][REC-043][REC-025][REC-026]
    #[test]
    fn timings_have_their_product_values() {
        assert_eq!(
            CheckTiming::default(),
            CheckTiming {
                first_check_ms: 60 * MIN,
                interval_ms: 5 * MIN,
                silence_ms: 10 * MIN,
                answer_ms: 2 * MIN,
                snooze_ms: 30 * MIN,
            }
        );
    }

    /// 1 時間たつまでは、会議の検出がなくても、ずっと無音でも、確かめない。
    // [REC-023]
    #[test]
    fn nothing_is_checked_during_the_first_hour() {
        let mut check = RecordingCheck::default();
        assert_eq!(run(&mut check, 0, 59, |m| signals(m, false, m)), None);
        assert_eq!(
            check.tick(&signals(60, false, 60), at(T0 + 60 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
    }

    /// 会議が続いている様子なら、1 時間を超えても確認は出さず、5 分ごとに確かめ直す。
    // [REC-023][REC-024][REC-043]
    #[test]
    fn a_meeting_that_goes_on_is_checked_every_five_minutes() {
        let mut check = RecordingCheck::default();
        // 会議が検出されていて、話し声もある
        assert_eq!(run(&mut check, 0, 180, |m| signals(m, true, 0)), None);
        // 63 分に話がやんだ: 60 分・65 分・70 分の確かめでは、まだ 10 分たっていない。75 分で 12 分になる
        let mut check = RecordingCheck::default();
        let quiet_from_63 = |m: i64| signals(m, true, (m - 63).max(0));
        assert_eq!(run(&mut check, 0, 74, quiet_from_63), None);
        assert_eq!(
            check.tick(&quiet_from_63(75), at(T0 + 75 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
    }

    /// 一時停止している間は確かめない。一時停止の時間は、録音の時間に入れない。
    // [REC-023]
    #[test]
    fn a_paused_recording_is_not_checked() {
        let mut check = RecordingCheck::default();
        let paused = Signals {
            paused: true,
            ..signals(90, false, 90)
        };
        assert_eq!(check.tick(&paused, at(T0)), None);
        assert_eq!(
            check.tick(&signals(59, false, 59), at(T0)),
            None,
            "一時停止を除いた時間が 1 時間に満たない"
        );
        assert_eq!(
            check.tick(&signals(60, false, 10), at(T0)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
    }

    /// この録音の間に検出していた会議が消えていれば、話し声があっても、終わったとみなす。
    /// 会議を一度も検出していない録音（対面の会議など）は、検出がないことだけでは終わったとみなさない。
    // [REC-024][REC-045]
    #[test]
    fn a_meeting_that_was_seen_and_is_gone_counts_as_ended() {
        let mut check = RecordingCheck::default();
        assert_eq!(run(&mut check, 0, 30, |m| signals(m, true, 0)), None);
        assert_eq!(
            run(&mut check, 31, 70, |m| signals(m, false, 0)),
            Some((60, CheckAction::Ask(EndSign::MeetingGone)))
        );

        let mut in_person = RecordingCheck::default();
        assert_eq!(
            run(&mut in_person, 0, 300, |m| signals(m, false, 0)),
            None,
            "検出したことのない会議を、終わったとみなしている"
        );
    }

    /// 「続ける」と答えたら、30 分たつまで確かめない。そのあとは、また 5 分ごとに確かめる。
    // [REC-025]
    #[test]
    fn keeping_on_waits_thirty_minutes() {
        let mut check = RecordingCheck::default();
        let quiet = |m: i64| signals(m, false, m);
        assert_eq!(
            check.tick(&quiet(60), at(T0 + 60 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
        assert_eq!(check.deadline(), Some(T0 + 62 * MIN));
        check.keep(61 * MIN);
        assert_eq!(check.deadline(), None);
        assert_eq!(run(&mut check, 61, 90, quiet), None);
        assert_eq!(
            check.tick(&quiet(91), at(T0 + 91 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
    }

    /// 答えがなければ 2 分後に止める。その時点で会議が続いている様子に戻っていれば、確認を取り下げ、5 分後にまた確かめる。
    // [REC-026]
    #[test]
    fn an_unanswered_question_stops_the_recording_after_two_minutes() {
        let mut check = RecordingCheck::default();
        let quiet = |m: i64| signals(m, false, m);
        assert_eq!(
            check.tick(&quiet(60), at(T0 + 60 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
        assert_eq!(check.tick(&quiet(61), at(T0 + 61 * MIN)), None);
        assert_eq!(check.tick(&quiet(61), at(T0 + 62 * MIN - 1)), None);
        assert_eq!(
            check.tick(&quiet(62), at(T0 + 62 * MIN)),
            Some(CheckAction::Stop(EndSign::Silence))
        );

        // 確認のあとに話し始めた
        let mut check = RecordingCheck::default();
        assert_eq!(
            check.tick(&quiet(60), at(T0 + 60 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );
        assert_eq!(
            check.tick(&signals(62, false, 0), at(T0 + 62 * MIN)),
            Some(CheckAction::Withdraw)
        );
        assert_eq!(run(&mut check, 63, 66, |m| signals(m, false, m - 62)), None);
        assert_eq!(
            check.tick(&signals(67, false, 10), at(T0 + 67 * MIN)),
            Some(CheckAction::Ask(EndSign::Silence))
        );

        // 検出が消えた会議は、話し声があっても止める
        let mut check = RecordingCheck::default();
        check.tick(&signals(10, true, 0), at(T0 + 10 * MIN));
        assert_eq!(
            check.tick(&signals(60, false, 0), at(T0 + 60 * MIN)),
            Some(CheckAction::Ask(EndSign::MeetingGone))
        );
        assert_eq!(
            check.tick(&signals(62, false, 0), at(T0 + 62 * MIN)),
            Some(CheckAction::Stop(EndSign::MeetingGone))
        );

        // 一時停止していても、答えがなければ止める
        let mut check = RecordingCheck::default();
        check.tick(&quiet(60), at(T0 + 60 * MIN));
        let paused = Signals {
            paused: true,
            ..quiet(60)
        };
        assert_eq!(
            check.tick(&paused, at(T0 + 62 * MIN)),
            Some(CheckAction::Stop(EndSign::Silence))
        );
    }

    // [REC-046]
    #[test]
    fn rollback_preserves_the_answer_wait_and_deadline() {
        for rollback in [30_000, 10 * MIN] {
            let mut check = RecordingCheck::default();
            check.tick(&signals(59, true, 0), at(T0 - MIN));
            let gone = signals(60, false, 0);
            assert_eq!(
                check.tick(&gone, at(T0)),
                Some(CheckAction::Ask(EndSign::MeetingGone))
            );
            assert_eq!(check.tick(&gone, at(T0 + MIN)), None);
            assert_eq!(
                check.tick(&gone, sample(T0 + MIN - rollback, T0 + MIN)),
                None
            );
            assert_eq!(check.deadline(), Some(T0 + 2 * MIN));
            assert_eq!(
                check.tick(&gone, sample(T0 + 2 * MIN - rollback - 1, T0 + 2 * MIN - 1)),
                None
            );
            assert_eq!(
                check.tick(&gone, sample(T0 + 2 * MIN - rollback, T0 + 2 * MIN)),
                Some(CheckAction::Stop(EndSign::MeetingGone))
            );
            assert_eq!(check.deadline(), None);
        }
    }

    // [POP-021][REC-046]
    #[test]
    fn opening_after_rollback_uses_the_remaining_answer_time() {
        for rollback in [30_000, 10 * MIN] {
            let mut check = RecordingCheck::default();
            let quiet = signals(60, false, 60);
            assert_eq!(check.remaining_ms(at(T0)), None);
            assert_eq!(
                check.tick(&quiet, at(T0)),
                Some(CheckAction::Ask(EndSign::Silence))
            );
            assert_eq!(check.tick(&quiet, at(T0 + 30_000)), None);
            let now = sample(T0 + 30_000 - rollback, T0 + 30_000);
            assert_eq!(check.tick(&quiet, now), None);
            assert_eq!(check.remaining_ms(now.offset(3_000)), Some(87_000));
            assert_eq!(check.deadline(), Some(T0 + 2 * MIN));
            assert_eq!(check.remaining_ms(now.offset(91_000)), Some(0));
            check.keep(60 * MIN);
            assert_eq!(check.remaining_ms(now.offset(91_000)), None);
        }
    }

    // [REC-008]
    #[test]
    fn resuming_a_running_timer_preserves_the_start() {
        let mut time = RecordingTime::start(sample(T0, T0));
        time.resume(at(T0 + MIN));
        assert_eq!(time.elapsed_ms(at(T0 + 2 * MIN)), 2 * MIN);
    }

    // [POP-021][REC-046]
    #[test]
    fn opening_before_the_next_poll_accounts_for_rollback() {
        for rollback in [30_000, 10 * MIN] {
            let mut check = RecordingCheck::default();
            let quiet = signals(60, false, 60);
            assert_eq!(
                check.tick(&quiet, at(T0)),
                Some(CheckAction::Ask(EndSign::Silence))
            );
            assert_eq!(check.tick(&quiet, at(T0 + 30_000)), None);
            assert_eq!(
                check.remaining_ms(sample(T0 + 31_000 - rollback, T0 + 31_000)),
                Some(89_000)
            );
            assert_eq!(check.deadline(), Some(T0 + 2 * MIN));
        }
    }

    // [REC-026]
    #[test]
    fn reading_zero_remaining_time_leaves_the_stop_to_the_next_poll() {
        let mut check = RecordingCheck::default();
        let quiet = signals(60, false, 60);
        check.tick(&quiet, at(T0));
        assert_eq!(check.remaining_ms(at(T0 + 121_000)), Some(0));
        assert_eq!(check.remaining_ms(at(T0 + 122_000)), Some(0));
        assert_eq!(
            check.tick(&quiet, at(T0 + 123_000)),
            Some(CheckAction::Stop(EndSign::Silence))
        );
    }

    // [REC-049]
    #[test]
    fn speech_immediately_after_rollback_restarts_silence() {
        let mut silence = Silence::new(at(T0));
        assert_eq!(silence.quiet_ms(at(T0 + MIN)), MIN);
        let now = T0 + MIN + 1_000 - 10 * MIN;
        silence.speech(sample(now, T0 + MIN + 1_000));
        assert_eq!(
            silence.quiet_ms(sample(now + 5_000, T0 + MIN + 6_000)),
            5_000
        );
    }

    // [REC-023]
    #[test]
    fn rollback_preserves_recorded_time_across_pauses() {
        let mut time = RecordingTime::start(sample(T0, T0));
        assert_eq!(time.elapsed_ms(at(T0 + 5 * MIN)), 5 * MIN);
        assert_eq!(
            time.running_since(sample(T0 - 5 * MIN, T0 + 5 * MIN)),
            Some(T0 - 10 * MIN)
        );
        time.pause(sample(T0 - 5 * MIN, T0 + 5 * MIN));
        assert_eq!(time.running_since(sample(T0 + MIN, T0 + 11 * MIN)), None);
        assert_eq!(time.elapsed_ms(sample(T0 + MIN, T0 + 11 * MIN)), 5 * MIN);
        time.resume(sample(T0 + MIN, T0 + 11 * MIN));
        assert_eq!(
            time.running_since(sample(T0 + 3 * MIN, T0 + 13 * MIN)),
            Some(T0 + MIN)
        );
        assert_eq!(
            time.elapsed_ms(sample(T0 + 3 * MIN, T0 + 13 * MIN)),
            7 * MIN
        );
        assert_eq!(
            time.elapsed_ms(sample(T0 + 2 * MIN, T0 + 13 * MIN)),
            7 * MIN
        );
        assert_eq!(
            time.elapsed_ms(sample(T0 + 3 * MIN, T0 + 14 * MIN)),
            8 * MIN
        );
        time.pause(sample(T0 + 4 * MIN, T0 + 15 * MIN));
        assert_eq!(time.elapsed_ms(sample(T0, T0 + 15 * MIN)), 9 * MIN);
    }

    // [REC-044][REC-049]
    #[test]
    fn rollback_preserves_silence_until_the_next_speech() {
        let mut silence = Silence::new(at(T0));
        assert_eq!(silence.quiet_ms(at(T0 + 8 * MIN)), 8 * MIN);
        assert_eq!(
            silence.quiet_ms(sample(T0 - 2 * MIN, T0 + 8 * MIN)),
            8 * MIN
        );
        assert_eq!(silence.quiet_ms(sample(T0, T0 + 10 * MIN)), 10 * MIN);
        silence.speech(at(T0 + 10 * MIN));
        assert_eq!(silence.quiet_ms(sample(T0 + MIN, T0 + 11 * MIN)), MIN);
        silence.speech(sample(T0 + MIN, T0 + 11 * MIN));
        silence.speech(sample(T0, T0 + 10 * MIN));
        assert_eq!(silence.quiet_ms(sample(T0 + 2 * MIN, T0 + 12 * MIN)), MIN);
    }

    // [REC-023][REC-024][REC-046]
    #[test]
    fn rollback_before_or_during_the_question_keeps_the_exact_stop_time() {
        for rollback in [30_000, 600_000] {
            for at in [30 * MIN, 61 * MIN] {
                let mut check = RecordingCheck::default();
                let mut time = RecordingTime::start(sample(T0, T0));
                let mut actions = Vec::new();
                for real in (0..=63 * MIN).step_by(5_000) {
                    let now = sample(T0 + real - if real >= at { rollback } else { 0 }, T0 + real);
                    let signals = Signals {
                        elapsed_ms: time.elapsed_ms(now),
                        ..signals(0, real < 10 * MIN, 0)
                    };
                    if let Some(action) = check.tick(&signals, now) {
                        actions.push((real, action));
                        if matches!(action, CheckAction::Stop(_)) {
                            break;
                        }
                    }
                }
                assert_eq!(
                    actions,
                    [
                        (60 * MIN, CheckAction::Ask(EndSign::MeetingGone)),
                        (62 * MIN, CheckAction::Stop(EndSign::MeetingGone)),
                    ]
                );
            }
        }
    }

    fn unanswered(shift: impl Fn(i64) -> i64) {
        let mut check = RecordingCheck::default();
        let quiet = signals(60, false, 60);
        let mut stopped = None;
        for ms in (0..=120_000).step_by(5_000) {
            let now = sample(T0 + ms + shift(ms), T0 + ms);
            match check.tick(&quiet, now) {
                Some(CheckAction::Ask(EndSign::Silence)) => assert_eq!(ms, 0),
                Some(CheckAction::Stop(EndSign::Silence)) => {
                    stopped = Some(ms);
                    break;
                }
                other => assert_eq!(other, None),
            }
            assert_eq!(check.deadline(), Some(T0 + 120_000));
        }
        assert_eq!(stopped, Some(120_000));
    }

    // [REC-046]
    #[test]
    fn restored_thirty_seconds_keeps_answer_wait() {
        unanswered(|ms| {
            if (20_000..40_000).contains(&ms) {
                -30_000
            } else {
                0
            }
        });
    }

    // [REC-046]
    #[test]
    fn restored_ten_minutes_keeps_answer_wait() {
        unanswered(|ms| {
            if (20_000..40_000).contains(&ms) {
                -600_000
            } else {
                0
            }
        });
    }

    // [REC-046]
    #[test]
    fn forward_change_keeps_answer_wait() {
        unanswered(|ms| if ms >= 20_000 { 600_000 } else { 0 });
    }

    // [REC-023][REC-049]
    #[test]
    fn restored_clock_during_a_meeting_does_not_trigger_a_question() {
        let mut time = RecordingTime::start(sample(T0, T0));
        let mut silence = Silence::new(sample(T0, T0));
        let mut check = RecordingCheck::default();
        for ms in (0..=80 * MIN).step_by(5_000) {
            let shift = if (70 * MIN..71 * MIN).contains(&ms) {
                -10 * MIN
            } else {
                0
            };
            let now = sample(T0 + ms + shift, T0 + ms);
            if ms <= 69 * MIN || ms >= 73 * MIN {
                silence.speech(now);
            }
            let state = Signals {
                elapsed_ms: time.elapsed_ms(now),
                quiet_ms: silence.quiet_ms(now),
                ..signals(0, true, 0)
            };
            assert_eq!(check.tick(&state, now), None, "{ms}");
        }
    }

    // [REC-023][REC-026][REC-046]
    #[test]
    fn sleep_counts_but_adjusting_the_clock_does_not() {
        let mut time = RecordingTime::start(sample(T0, T0));
        let mut check = RecordingCheck::default();
        let quiet = signals(60, false, 60);
        check.tick(&quiet, sample(T0, T0));
        let changed = sample(T0 + 600_000, T0);
        assert_eq!(check.remaining_ms(changed), Some(120_000));
        let resumed = sample(T0 + 720_000, T0 + 120_000);
        assert_eq!(time.elapsed_ms(resumed), 120_000);
        assert_eq!(
            check.tick(&quiet, resumed),
            Some(CheckAction::Stop(EndSign::Silence))
        );
    }

    // [REC-025]
    #[test]
    fn repeated_wall_time_does_not_reuse_an_answer_deadline() {
        let mut check = RecordingCheck::default();
        let first = signals(60, false, 60);
        check.tick(&first, at(T0));
        let deadline = check.deadline().unwrap();
        check.keep(first.elapsed_ms);
        let next = signals(90, false, 90);
        check.tick(&next, sample(T0, T0 + 30 * MIN));
        assert_eq!(check.deadline(), Some(deadline + 30 * MIN));
    }
}
