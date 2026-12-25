//! 1 回の録音で会議の相棒を動かす回数と、同じ資料を続けて探さないための条件。

use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::search::normalize::normalize;

const JUDGE_LIMIT: usize = 100;
const SELECT_LIMIT: usize = 40;
const REPEAT_WINDOW: Duration = Duration::from_secs(5 * 60);
const FAILURE_NOTICE: usize = 3;
pub const SEARCH_TIMEOUT: Duration = Duration::from_secs(30);
pub const CONCURRENT_SEARCHES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AiOperation {
    Judge,
    Select,
}

#[derive(Default)]
pub struct Limits {
    judged: usize,
    selected: usize,
    requested: HashMap<String, Instant>,
    failures: usize,
    failure_notified: bool,
}

impl Limits {
    pub fn reached(&self) -> bool {
        self.judged >= JUDGE_LIMIT || self.selected >= SELECT_LIMIT
    }

    /// 上限に達した呼び出しは許可し、それ以降の呼び出しを断る。
    pub fn begin(&mut self, op: AiOperation) -> bool {
        if self.reached() {
            return false;
        }
        match op {
            AiOperation::Judge => self.judged += 1,
            AiOperation::Select => self.selected += 1,
        }
        true
    }

    /// 判定が「求めている」だった時点を記録し、直前にも求められていたかを返す。
    pub fn already_requested(&mut self, target: &str, now: Instant) -> bool {
        self.requested
            .retain(|_, at| now.duration_since(*at) <= REPEAT_WINDOW);
        let key = normalize(target)
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_lowercase();
        self.requested.insert(key, now).is_some()
    }

    pub fn succeeded(&mut self) {
        self.failures = 0;
    }

    /// 3 回連続で失敗した最初の一度だけ true を返す。
    pub fn failed(&mut self) -> bool {
        self.failures += 1;
        if self.failures < FAILURE_NOTICE || self.failure_notified {
            return false;
        }
        self.failure_notified = true;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // [CMP-008]
    #[test]
    fn repeats_within_five_minutes_of_the_latest_request_are_skipped() {
        let mut limits = Limits::default();
        let now = Instant::now();
        assert!(!limits.already_requested("手順 ＡＥ ｶﾞ", now));
        let next = now + REPEAT_WINDOW;
        assert!(limits.already_requested("手順aeガ", next));
        assert!(!limits.already_requested(
            "手順 ae ガ",
            next + REPEAT_WINDOW + Duration::from_millis(1)
        ));
    }

    // [CMP-010][CMP-060]
    #[test]
    fn reaching_either_limit_disallows_both_kinds_of_call() {
        for (op, max) in [
            (AiOperation::Judge, JUDGE_LIMIT),
            (AiOperation::Select, SELECT_LIMIT),
        ] {
            let mut limits = Limits::default();
            for _ in 0..max {
                assert!(!limits.reached());
                assert!(limits.begin(op));
            }
            assert!(limits.reached());
            assert!(!limits.begin(AiOperation::Judge));
            assert!(!limits.begin(AiOperation::Select));
        }
    }

    // [CMP-017]
    #[test]
    fn a_success_resets_the_failure_streak_and_the_notice_is_issued_once() {
        let mut limits = Limits::default();
        assert!(!limits.failed());
        assert!(!limits.failed());
        limits.succeeded();
        assert!(!limits.failed());
        assert!(!limits.failed());
        assert!(limits.failed());
        limits.succeeded();
        for _ in 0..4 {
            assert!(!limits.failed());
        }
    }
}
