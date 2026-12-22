//! 会議の相棒: 録音中の発言から資料を求める発言を見つけ、答えに使える資料を探して選ぶ。
//!
//! - [`trigger`]: 候補の発言か（PC の中だけで決める）
//! - [`candidates`]: 探し先を探して候補にし、AI に送る形を作る
//! - [`ai`]: 判定と選択（Anthropic の Messages API）

pub mod ai;
pub mod candidates;
pub mod limits;
mod results;
pub mod trigger;

use std::future::Future;

pub use ai::{Found, JudgeInput, Judgement, Selection};
pub use candidates::{Candidate, CurrentNote, Period, SourceKind};
pub use results::CompanionResult;

use crate::claude::ClaudeClient;
use crate::error::Result;

/// 判定と選択を行うもの。
pub trait Assistant {
    fn judge(&self, input: &JudgeInput) -> impl Future<Output = Result<Judgement>> + Send;
    fn select(
        &self,
        utterance: &str,
        target: &str,
        candidates: &[Candidate],
    ) -> impl Future<Output = Result<Selection>> + Send;
}

impl Assistant for ClaudeClient {
    fn judge(&self, input: &JudgeInput) -> impl Future<Output = Result<Judgement>> + Send {
        ai::judge(self, input)
    }

    fn select(
        &self,
        utterance: &str,
        target: &str,
        candidates: &[Candidate],
    ) -> impl Future<Output = Result<Selection>> + Send {
        ai::select(self, utterance, target, candidates)
    }
}
