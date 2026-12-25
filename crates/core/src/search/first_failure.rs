//! 失敗のうち、デバッグ用のログに記録するものを選ぶ。

use std::collections::BTreeSet;

/// 成功をはさまずに続いた失敗は、はじめの 1 件だけを記録する。
/// 失敗してまだ成功していないものは、ほかのものが成功したあとに失敗しても記録しない。
#[derive(Debug)]
pub(super) struct FirstFailure<K> {
    /// 失敗してから、まだ成功していないもの
    failed: BTreeSet<K>,
    /// 失敗を記録してから、まだ何も成功していない
    recorded: bool,
}

impl<K: Ord> Default for FirstFailure<K> {
    fn default() -> Self {
        Self {
            failed: BTreeSet::new(),
            recorded: false,
        }
    }
}

impl<K: Ord> FirstFailure<K> {
    /// `key` の失敗を受け付ける。記録する失敗なら true。
    pub fn failed(&mut self, key: K) -> bool {
        if !self.failed.insert(key) || self.recorded {
            return false;
        }
        self.recorded = true;
        true
    }

    pub fn succeeded(&mut self, key: &K) {
        self.failed.remove(key);
        self.recorded = false;
    }

    /// `keep` が false のものは、次の失敗を新しい失敗として扱う（行を消して、書き直す対象でなくなったもの）。
    pub fn retain(&mut self, keep: impl FnMut(&K) -> bool) {
        self.failed.retain(keep);
    }
}
