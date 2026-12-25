//! 外部 API 呼び出しの再試行（指数バックオフ）。

use std::future::Future;
use std::time::Duration;

use crate::error::{CoreError, Result};

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// 最初の試行を含む最大回数
    pub max_attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        // E2E テスト用のビルド（feature `e2e`）でだけ、待ち時間を縮められる
        #[cfg(feature = "e2e")]
        if let Some(shortened) = crate::e2e::retry_policy(&Self::STANDARD) {
            return shortened;
        }
        Self::STANDARD
    }
}

impl RetryPolicy {
    const STANDARD: Self = Self {
        max_attempts: 4,
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(8),
    };

    /// n 回目（0 始まり）の失敗後に待つ時間: 1s, 2s, 4s, 8s, 8s …
    pub fn delay_after(&self, failure_index: u32) -> Duration {
        let factor = 2u32.saturating_pow(failure_index);
        self.base_delay.saturating_mul(factor).min(self.max_delay)
    }
}

/// 再試行すれば直る見込みのあるエラーか。通信エラー・レート制限・サーバーエラーが対象。
/// キーの誤り（401）やリクエスト不正（400）は何度送っても同じなので再試行しない。
pub fn is_retryable(err: &CoreError) -> bool {
    match err {
        CoreError::Http(_) => true,
        CoreError::Api { status, .. } => *status == 408 || *status == 429 || *status >= 500,
        _ => false,
    }
}

/// 再試行における 1 回の試行の文脈。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryAttempt {
    /// 今回の試行回数（1 始まり）。
    pub attempt: u32,
    /// 最初の試行を含む最大回数。
    pub max_attempts: u32,
}

impl RetryAttempt {
    /// このエラーで次の再試行を行うか。
    pub fn will_retry(self, err: &CoreError) -> bool {
        self.attempt < self.max_attempts && is_retryable(err)
    }
}

/// `op` を最大 `policy.max_attempts` 回まで試す。各試行に 1 始まりの [`RetryAttempt`] を渡し、
/// 再試行の前に `on_retry(失敗した試行回数, エラー)` を呼ぶ。
pub async fn retry_async_with_attempt<T, F, Fut>(
    policy: &RetryPolicy,
    mut op: F,
    mut on_retry: impl FnMut(u32, &CoreError),
) -> Result<T>
where
    F: FnMut(RetryAttempt) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let max_attempts = policy.max_attempts.max(1);
    let mut failure_index = 0;
    loop {
        let info = RetryAttempt {
            attempt: failure_index + 1,
            max_attempts,
        };
        match op(info).await {
            Ok(value) => return Ok(value),
            Err(err) if info.will_retry(&err) => {
                on_retry(info.attempt, &err);
                tokio::time::sleep(policy.delay_after(failure_index)).await;
                failure_index += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// `op` を最大 `policy.max_attempts` 回まで試す。再試行の前に `on_retry(試行回数, エラー)` を呼ぶ。
pub async fn retry_async<T, F, Fut>(
    policy: &RetryPolicy,
    mut op: F,
    on_retry: impl FnMut(u32, &CoreError),
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    retry_async_with_attempt(policy, |_| op(), on_retry).await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;

    fn fast() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(2),
        }
    }

    fn api(status: u16) -> CoreError {
        CoreError::Api {
            service: "test",
            status,
            message: String::new(),
        }
    }

    // [ERR-014]
    #[test]
    fn delays_grow_exponentially_up_to_max() {
        let p = RetryPolicy::default();
        let secs: Vec<u64> = (0..5).map(|i| p.delay_after(i).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 8]);
    }

    // [ERR-006][MIN-016]
    #[test]
    fn retryable_classification() {
        assert!(is_retryable(&CoreError::http_with(
            "timeout",
            crate::error::ErrorKind::Network,
            None,
            None,
        )));
        assert!(is_retryable(&api(429)));
        assert!(is_retryable(&api(503)));
        assert!(!is_retryable(&api(401)));
        assert!(!is_retryable(&api(400)));
        assert!(!is_retryable(&CoreError::MissingApiKey("OpenAI")));
    }

    // [ERR-006]
    #[test]
    fn timeouts_and_every_server_error_are_retried_but_other_client_errors_are_not() {
        for status in [408, 429, 500, 502, 529, 599] {
            assert!(is_retryable(&api(status)), "HTTP {status}");
        }
        for status in [400, 401, 403, 404, 413, 422, 499] {
            assert!(!is_retryable(&api(status)), "HTTP {status}");
        }
    }

    // [ERR-006]
    #[tokio::test]
    async fn succeeds_after_transient_failures() {
        let calls = AtomicU32::new(0);
        let mut retries = Vec::new();
        let result = retry_async(
            &fast(),
            || async {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                if n < 2 {
                    Err(api(500))
                } else {
                    Ok("ok")
                }
            },
            |attempt, _| retries.push(attempt),
        )
        .await;
        assert_eq!(result.unwrap(), "ok");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(retries, [1, 2]);
    }

    // [ERR-014]
    #[tokio::test]
    async fn gives_up_after_max_attempts() {
        let calls = AtomicU32::new(0);
        let result: Result<()> = retry_async(
            &fast(),
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(api(503))
            },
            |_, _| {},
        )
        .await;
        assert!(matches!(result, Err(CoreError::Api { status: 503, .. })));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    // [ERR-006]
    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let calls = AtomicU32::new(0);
        let result: Result<()> = retry_async(
            &fast(),
            || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(api(401))
            },
            |_, _| {},
        )
        .await;
        assert!(result.is_err());
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    // [ERR-006][ERR-014]
    #[tokio::test]
    async fn retry_async_with_attempt_reports_attempt_numbers_and_will_retry() {
        // 503 を 1 回返した後に成功する
        let seen = std::sync::Mutex::new(Vec::new());
        let ok = retry_async_with_attempt(
            &fast(),
            |info| {
                let seen = &seen;
                async move {
                    if info.attempt == 1 {
                        let err = api(503);
                        seen.lock().unwrap().push((
                            info.attempt,
                            info.max_attempts,
                            info.will_retry(&err),
                        ));
                        Err(err)
                    } else {
                        seen.lock()
                            .unwrap()
                            .push((info.attempt, info.max_attempts, false));
                        Ok("recovered")
                    }
                }
            },
            |_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(ok, "recovered");
        assert_eq!(*seen.lock().unwrap(), vec![(1, 3, true), (2, 3, false)]);

        // 上限まで 503 が続くと、最後の試行だけ will_retry が false になる
        let seen = std::sync::Mutex::new(Vec::new());
        let err: Result<()> = retry_async_with_attempt(
            &fast(),
            |info| {
                let seen = &seen;
                async move {
                    let err = api(503);
                    seen.lock().unwrap().push((
                        info.attempt,
                        info.max_attempts,
                        info.will_retry(&err),
                    ));
                    Err(err)
                }
            },
            |_, _| {},
        )
        .await;
        assert!(matches!(err, Err(CoreError::Api { status: 503, .. })));
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(1, 3, true), (2, 3, true), (3, 3, false)]
        );

        // 401 は 1 回目で will_retry が false になり再試行しない
        let seen = std::sync::Mutex::new(Vec::new());
        let err: Result<()> = retry_async_with_attempt(
            &fast(),
            |info| {
                let seen = &seen;
                async move {
                    let err = api(401);
                    seen.lock().unwrap().push((
                        info.attempt,
                        info.max_attempts,
                        info.will_retry(&err),
                    ));
                    Err(err)
                }
            },
            |_, _| {},
        )
        .await;
        assert!(matches!(err, Err(CoreError::Api { status: 401, .. })));
        assert_eq!(*seen.lock().unwrap(), vec![(1, 3, false)]);

        // max_attempts が 0 でも 1 回だけ試行し、max_attempts は 1 として扱う
        let zero = RetryPolicy {
            max_attempts: 0,
            ..fast()
        };
        let seen = std::sync::Mutex::new(Vec::new());
        let err: Result<()> = retry_async_with_attempt(
            &zero,
            |info| {
                let seen = &seen;
                async move {
                    let err = api(503);
                    seen.lock().unwrap().push((
                        info.attempt,
                        info.max_attempts,
                        info.will_retry(&err),
                    ));
                    Err(err)
                }
            },
            |_, _| {},
        )
        .await;
        assert!(err.is_err());
        assert_eq!(*seen.lock().unwrap(), vec![(1, 1, false)]);
    }
}
