use std::future::Future;
use std::time::Duration;

use tokio::time::sleep;

use super::error_mapping::ClaudeHttpError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    pub max_attempts: usize,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
}

pub const DEFAULT_RETRY_POLICY: RetryPolicy = RetryPolicy {
    max_attempts: 3,
    base_delay_ms: 250,
    max_delay_ms: 2_000,
};

pub fn next_retry_delay(attempt: usize, policy: RetryPolicy) -> Duration {
    let multiplier = 2_u64.saturating_pow(attempt.saturating_sub(1) as u32);
    Duration::from_millis(
        (policy.base_delay_ms.saturating_mul(multiplier)).min(policy.max_delay_ms),
    )
}

/// Total attempts when the provider is overloaded or rate limiting (see `overloaded`).
const OVERLOAD_MAX_ATTEMPTS: usize = 7;
/// Longest single wait, whatever `Retry-After` asks for.
const OVERLOAD_MAX_WAIT: Duration = Duration::from_secs(60);

fn max_attempts(error: &ClaudeHttpError, policy: RetryPolicy) -> usize {
    if error.overloaded() {
        policy.max_attempts.max(OVERLOAD_MAX_ATTEMPTS)
    } else {
        policy.max_attempts
    }
}

/// A busy provider is given real time to recover: the server's `Retry-After` when it sent
/// one, else a backoff that starts at 8x the policy's base (2s by default) and doubles.
fn retry_delay(error: &ClaudeHttpError, attempt: usize, policy: RetryPolicy) -> Duration {
    if !error.overloaded() {
        return next_retry_delay(attempt, policy);
    }
    if let ClaudeHttpError::RateLimit {
        retry_after: Some(seconds),
        ..
    } = error
    {
        // Scaled like the backoff so a zero-delay test policy stays instant.
        if policy.base_delay_ms > 0 {
            return Duration::from_secs(*seconds).min(OVERLOAD_MAX_WAIT);
        }
    }
    let multiplier = 2_u64.saturating_pow(attempt.saturating_sub(1) as u32);
    Duration::from_millis(
        policy
            .base_delay_ms
            .saturating_mul(8)
            .saturating_mul(multiplier),
    )
    .min(OVERLOAD_MAX_WAIT)
}

pub fn should_retry(error: &ClaudeHttpError) -> bool {
    error.retryable()
}

pub async fn run_with_retry<T, F, Fut>(
    mut operation: F,
    policy: RetryPolicy,
) -> Result<T, ClaudeHttpError>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<T, ClaudeHttpError>>,
{
    let mut attempt = 1;
    loop {
        match operation(attempt).await {
            Ok(value) => return Ok(value),
            Err(error) if attempt < max_attempts(&error, policy) && should_retry(&error) => {
                sleep(retry_delay(&error, attempt, policy)).await;
                attempt += 1;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn computes_exponential_backoff_with_cap() {
        let policy = RetryPolicy {
            max_attempts: 4,
            base_delay_ms: 100,
            max_delay_ms: 250,
        };

        assert_eq!(next_retry_delay(1, policy), Duration::from_millis(100));
        assert_eq!(next_retry_delay(2, policy), Duration::from_millis(200));
        assert_eq!(next_retry_delay(3, policy), Duration::from_millis(250));
    }

    #[tokio::test]
    async fn retries_retryable_errors_until_success() {
        let calls = Arc::new(Mutex::new(0usize));
        let calls_clone = Arc::clone(&calls);

        let result = run_with_retry(
            move |_| {
                let calls_clone = Arc::clone(&calls_clone);
                async move {
                    let mut count = calls_clone.lock().unwrap();
                    *count += 1;
                    if *count < 3 {
                        Err(ClaudeHttpError::Network {
                            retryable: true,
                            detail: None,
                        })
                    } else {
                        Ok("ok")
                    }
                }
            },
            RetryPolicy {
                max_attempts: 3,
                base_delay_ms: 0,
                max_delay_ms: 0,
            },
        )
        .await;

        assert_eq!(result.unwrap(), "ok");
        assert_eq!(*calls.lock().unwrap(), 3);
    }

    #[tokio::test]
    async fn stops_on_non_retryable_errors() {
        let result = run_with_retry(
            |_| async {
                Err::<(), _>(ClaudeHttpError::Validation {
                    field: "request".to_string(),
                    message: "bad".to_string(),
                })
            },
            DEFAULT_RETRY_POLICY,
        )
        .await;

        assert!(matches!(result, Err(ClaudeHttpError::Validation { .. })));
    }

    #[test]
    fn a_busy_provider_gets_longer_waits_and_more_attempts() {
        let policy = DEFAULT_RETRY_POLICY;
        let limited = ClaudeHttpError::RateLimit {
            retry_after: None,
            detail: None,
        };
        assert_eq!(max_attempts(&limited, policy), 7);
        assert_eq!(retry_delay(&limited, 1, policy), Duration::from_secs(2));
        assert_eq!(retry_delay(&limited, 4, policy), Duration::from_secs(16));
        assert_eq!(retry_delay(&limited, 9, policy), OVERLOAD_MAX_WAIT);
        // the server's own number wins, capped
        let told = ClaudeHttpError::RateLimit {
            retry_after: Some(12),
            detail: None,
        };
        assert_eq!(retry_delay(&told, 1, policy), Duration::from_secs(12));
        let absurd = ClaudeHttpError::RateLimit {
            retry_after: Some(86_400),
            detail: None,
        };
        assert_eq!(retry_delay(&absurd, 1, policy), OVERLOAD_MAX_WAIT);
        // a dropped connection keeps the short policy
        let dropped = ClaudeHttpError::Network {
            retryable: true,
            detail: Some("Connection refused".into()),
        };
        assert_eq!(max_attempts(&dropped, policy), 3);
        assert_eq!(retry_delay(&dropped, 1, policy), Duration::from_millis(250));
    }
}
