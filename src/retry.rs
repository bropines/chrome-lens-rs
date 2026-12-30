//! Retry policy, `Retry-After` parsing, and jittered exponential backoff.
//!
//! Defaults mirror `chrome-lens-py` so both clients behave consistently on
//! transient HTTP errors (429 and 5xx).

use std::future::Future;
use std::time::Duration;

use tokio::time::{Instant, sleep};

/// Default number of retry attempts after the initial request fails.
pub const DEFAULT_MAX_RETRIES: u32 = 2;

/// Base delay for exponential backoff, in seconds.
pub const DEFAULT_BACKOFF_BASE_SECS: f64 = 1.0;

/// Maximum backoff delay cap, in seconds.
pub const DEFAULT_BACKOFF_MAX_SECS: f64 = 30.0;

/// HTTP status codes considered transient and safe to retry.
pub const RETRYABLE_STATUSES: &[u16] = &[429, 500, 502, 503, 504];

/// Classification result returned by the retry classifier closure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetryDecision {
    /// Whether the failed attempt should be retried.
    pub retry: bool,
    /// Optional server-requested delay (e.g. from a `Retry-After` header).
    /// When `None`, exponential backoff is used.
    pub retry_after: Option<Duration>,
}

impl RetryDecision {
    /// Do not retry this error.
    #[must_use]
    pub const fn no() -> Self {
        Self {
            retry: false,
            retry_after: None,
        }
    }

    /// Retry this error using the default exponential backoff schedule.
    #[must_use]
    pub const fn yes() -> Self {
        Self {
            retry: true,
            retry_after: None,
        }
    }

    /// Retry this error after waiting `delay`.
    #[must_use]
    pub const fn after(delay: Duration) -> Self {
        Self {
            retry: true,
            retry_after: Some(delay),
        }
    }
}

/// Returns `true` when `status` is a transient HTTP status worth retrying.
#[must_use]
pub fn is_retryable_status(status: u16) -> bool {
    RETRYABLE_STATUSES.contains(&status)
}

/// Parses a numeric `Retry-After` header value (integer or fractional seconds).
///
/// Invalid, negative, non-finite, or overflowing values are ignored and return
/// `None`.
#[must_use]
pub fn parse_retry_after(header: &str) -> Option<Duration> {
    let trimmed = header.trim();
    if trimmed.is_empty() {
        return None;
    }
    let secs: f64 = trimmed.parse().ok()?;
    if !secs.is_finite() || secs < 0.0 {
        return None;
    }
    Duration::try_from_secs_f64(secs).ok()
}

/// Computes a jittered exponential backoff delay for zero-based `attempt`.
///
/// The raw delay is `base_secs * 2^attempt` capped at `max_secs`, multiplied by
/// a small random jitter factor in `[0.85, 1.15)` and clamped to `[0, max_secs]`.
#[must_use]
pub fn backoff_delay(attempt: u32, base_secs: f64, max_secs: f64) -> Duration {
    if !base_secs.is_finite() || !max_secs.is_finite() || base_secs <= 0.0 || max_secs <= 0.0 {
        return Duration::ZERO;
    }
    let exp = base_secs * 2.0_f64.powi(attempt.min(30) as i32);
    let capped = exp.min(max_secs);
    let jitter = 0.85 + rand::random::<f64>() * 0.30;
    let secs = (capped * jitter).clamp(0.0, max_secs);
    Duration::try_from_secs_f64(secs).unwrap_or(Duration::ZERO)
}

/// Runs `op(attempt)` with up to `max_retries` retries and an optional total
/// `deadline`.
///
/// `classify` inspects each error and returns a [`RetryDecision`] indicating
/// whether to retry and an optional `Retry-After` override.
pub async fn retry_async<T, E, F, Fut, C>(
    max_retries: u32,
    deadline: Option<Duration>,
    mut op: F,
    mut classify: C,
) -> Result<T, E>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T, E>>,
    C: FnMut(&E) -> RetryDecision,
{
    let start = Instant::now();
    let mut attempt = 0_u32;

    loop {
        match op(attempt).await {
            Ok(value) => return Ok(value),
            Err(err) => {
                if attempt >= max_retries {
                    return Err(err);
                }
                let decision = classify(&err);
                if !decision.retry {
                    return Err(err);
                }

                let delay = decision.retry_after.unwrap_or_else(|| {
                    backoff_delay(attempt, DEFAULT_BACKOFF_BASE_SECS, DEFAULT_BACKOFF_MAX_SECS)
                });

                if let Some(limit) = deadline {
                    let elapsed = start.elapsed();
                    if elapsed >= limit || delay >= limit - elapsed {
                        return Err(err);
                    }
                }

                sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_statuses_match_spec() {
        for &status in RETRYABLE_STATUSES {
            assert!(is_retryable_status(status), "expected {status} retryable");
        }
        for status in [200, 204, 400, 401, 403, 404, 422] {
            assert!(
                !is_retryable_status(status),
                "expected {status} non-retryable"
            );
        }
    }

    #[test]
    fn parse_retry_after_handles_valid_and_invalid() {
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after(" 2.5 "), Some(Duration::from_millis(2500)));
        assert_eq!(parse_retry_after(""), None);
        assert_eq!(parse_retry_after("   "), None);
        assert_eq!(parse_retry_after("-1"), None);
        assert_eq!(parse_retry_after("NaN"), None);
        assert_eq!(parse_retry_after("inf"), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT"), None);
    }

    #[test]
    fn backoff_delay_respects_bounds() {
        for attempt in 0..8 {
            let d = backoff_delay(attempt, 1.0, 10.0);
            assert!(d <= Duration::from_secs(10));
        }
        assert_eq!(backoff_delay(0, 0.0, 10.0), Duration::ZERO);
        assert_eq!(backoff_delay(0, 1.0, 0.0), Duration::ZERO);
        assert_eq!(backoff_delay(0, f64::NAN, 10.0), Duration::ZERO);
    }

    #[tokio::test]
    async fn retry_async_succeeds_after_transient_error() {
        let mut calls = 0_u32;
        let result: Result<&str, u16> = retry_async(
            2,
            Some(Duration::from_secs(5)),
            |attempt| {
                calls += 1;
                async move {
                    if attempt < 2 {
                        Err(503)
                    } else {
                        Ok("ok")
                    }
                }
            },
            |status| {
                if is_retryable_status(*status) {
                    RetryDecision::after(Duration::from_millis(1))
                } else {
                    RetryDecision::no()
                }
            },
        )
        .await;

        assert_eq!(result, Ok("ok"));
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn retry_async_stops_on_non_retryable() {
        let mut calls = 0_u32;
        let result: Result<(), u16> = retry_async(
            3,
            None,
            |_| {
                calls += 1;
                async { Err(400) }
            },
            |status| {
                if is_retryable_status(*status) {
                    RetryDecision::after(Duration::from_millis(1))
                } else {
                    RetryDecision::no()
                }
            },
        )
        .await;

        assert_eq!(result, Err(400));
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn retry_async_stops_when_delay_exceeds_deadline() {
        let mut calls = 0_u32;
        let result: Result<(), u16> = retry_async(
            3,
            Some(Duration::from_millis(50)),
            |_| {
                calls += 1;
                async { Err(429) }
            },
            |_| RetryDecision::after(Duration::from_secs(10)),
        )
        .await;

        assert_eq!(result, Err(429));
        assert_eq!(calls, 1);
    }
}
