//! Retry, backoff, rate-limit and timeout policy for one client.
//!
//! Every knob has a documented default and can be overridden through a
//! `DUCKWEED_*` environment variable; an unparsable or out-of-range value is a
//! [`Error::Config`] rather than a silent fallback, so a typo fails loudly.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::{Error, Result};

/// Bounds for the environment overrides, so a typo cannot disable a timeout
/// or make the client wait for days.
const MAX_ATTEMPTS_RANGE: (u64, u64) = (1, 10);
const BACKOFF_BASE_MS_RANGE: (u64, u64) = (0, 60_000);
const BACKOFF_MAX_MS_RANGE: (u64, u64) = (0, 600_000);
const MIN_INTERVAL_MS_RANGE: (u64, u64) = (0, 60_000);
const CONNECT_TIMEOUT_SECS_RANGE: (u64, u64) = (1, 600);
const READ_TIMEOUT_SECS_RANGE: (u64, u64) = (1, 3_600);
const REQUEST_TIMEOUT_SECS_RANGE: (u64, u64) = (1, 3_600);
const GENERATION_TIMEOUT_SECS_RANGE: (u64, u64) = (1, 86_400);

/// Transport behaviour for one [`crate::LlmClient`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestPolicy {
    /// Total attempts per request, including the first one (`1` disables retry).
    pub max_attempts: u32,
    /// First backoff wait; doubles per attempt up to `backoff_max`.
    pub backoff_base: Duration,
    /// Upper bound for one backoff wait (a server `Retry-After` may exceed it).
    pub backoff_max: Duration,
    /// Minimum spacing between two requests of the same client (client-side
    /// rate limit; `0` disables it).
    pub min_interval: Duration,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Maximum idle time between two reads of a response body.
    pub read_timeout: Duration,
    /// Total budget for one non-streaming request (model listing).
    pub request_timeout: Duration,
    /// Total wall-clock budget for one streaming generation, retries included.
    pub generation_timeout: Duration,
}

impl RequestPolicy {
    /// Documented defaults: 4 attempts, 500ms→30s backoff, 200ms spacing,
    /// 30s connect, 120s idle read, 60s non-streaming request, 10 minutes per
    /// generation.
    pub fn defaults() -> Self {
        Self {
            max_attempts: 4,
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            min_interval: Duration::from_millis(200),
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(120),
            request_timeout: Duration::from_secs(60),
            generation_timeout: Duration::from_secs(600),
        }
    }

    /// Defaults overridden by `DUCKWEED_*` environment variables.
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Same as [`RequestPolicy::from_env`] but reading from an arbitrary source,
    /// which keeps the parsing rules testable without touching the environment.
    pub(crate) fn from_lookup<F>(lookup: F) -> Result<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        let defaults = Self::defaults();
        let max_attempts = number(&lookup, "DUCKWEED_MAX_ATTEMPTS", MAX_ATTEMPTS_RANGE)?
            .map(|value| value as u32)
            .unwrap_or(defaults.max_attempts);
        let backoff_base = millis(
            &lookup,
            "DUCKWEED_RETRY_BASE_MS",
            BACKOFF_BASE_MS_RANGE,
            defaults.backoff_base,
        )?;
        let backoff_max = millis(
            &lookup,
            "DUCKWEED_RETRY_MAX_MS",
            BACKOFF_MAX_MS_RANGE,
            defaults.backoff_max,
        )?;
        if backoff_base > backoff_max {
            return Err(Error::Config(format!(
                "DUCKWEED_RETRY_BASE_MS（{} 毫秒）不能大于 DUCKWEED_RETRY_MAX_MS（{} 毫秒）",
                backoff_base.as_millis(),
                backoff_max.as_millis()
            )));
        }
        Ok(Self {
            max_attempts,
            backoff_base,
            backoff_max,
            min_interval: millis(
                &lookup,
                "DUCKWEED_MIN_INTERVAL_MS",
                MIN_INTERVAL_MS_RANGE,
                defaults.min_interval,
            )?,
            connect_timeout: secs(
                &lookup,
                "DUCKWEED_CONNECT_TIMEOUT_SECS",
                CONNECT_TIMEOUT_SECS_RANGE,
                defaults.connect_timeout,
            )?,
            read_timeout: secs(
                &lookup,
                "DUCKWEED_READ_TIMEOUT_SECS",
                READ_TIMEOUT_SECS_RANGE,
                defaults.read_timeout,
            )?,
            request_timeout: secs(
                &lookup,
                "DUCKWEED_REQUEST_TIMEOUT_SECS",
                REQUEST_TIMEOUT_SECS_RANGE,
                defaults.request_timeout,
            )?,
            generation_timeout: secs(
                &lookup,
                "DUCKWEED_GENERATION_TIMEOUT_SECS",
                GENERATION_TIMEOUT_SECS_RANGE,
                defaults.generation_timeout,
            )?,
        })
    }
}

impl Default for RequestPolicy {
    fn default() -> Self {
        Self::defaults()
    }
}

fn number<F>(lookup: &F, name: &str, range: (u64, u64)) -> Result<Option<u64>>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = lookup(name) else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let value: u64 = raw
        .parse()
        .map_err(|_| Error::Config(format!("环境变量 {name} 的值 {raw:?} 不是非负整数")))?;
    if value < range.0 || value > range.1 {
        return Err(Error::Config(format!(
            "环境变量 {name} 的值 {value} 超出允许范围 {}–{}",
            range.0, range.1
        )));
    }
    Ok(Some(value))
}

fn millis<F>(lookup: &F, name: &str, range: (u64, u64), fallback: Duration) -> Result<Duration>
where
    F: Fn(&str) -> Option<String>,
{
    Ok(number(lookup, name, range)?
        .map(Duration::from_millis)
        .unwrap_or(fallback))
}

fn secs<F>(lookup: &F, name: &str, range: (u64, u64), fallback: Duration) -> Result<Duration>
where
    F: Fn(&str) -> Option<String>,
{
    Ok(number(lookup, name, range)?
        .map(Duration::from_secs)
        .unwrap_or(fallback))
}

/// Round a timeout up to whole seconds so a sub-second limit still reports a
/// meaningful duration instead of `0 秒`.
pub(crate) fn ceil_secs(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// Serialises requests of one client so they stay at least `min_interval` apart.
#[derive(Clone, Default)]
pub(crate) struct Throttle {
    last: Arc<Mutex<Option<Instant>>>,
}

impl Throttle {
    /// Wait until `min_interval` has passed since the previous call.
    ///
    /// The lock is held while sleeping, so concurrent callers queue up instead
    /// of all waking at the same instant.
    pub(crate) async fn wait(&self, min_interval: Duration) {
        if min_interval.is_zero() {
            return;
        }
        let mut last = self.last.lock().await;
        if let Some(previous) = *last {
            tokio::time::sleep_until(previous + min_interval).await;
        }
        *last = Some(Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string())
        }
    }

    #[test]
    fn defaults_match_the_documented_values() {
        let policy = RequestPolicy::defaults();
        assert_eq!(policy.max_attempts, 4);
        assert_eq!(policy.backoff_base, Duration::from_millis(500));
        assert_eq!(policy.backoff_max, Duration::from_secs(30));
        assert_eq!(policy.min_interval, Duration::from_millis(200));
        assert_eq!(policy.connect_timeout, Duration::from_secs(30));
        assert_eq!(policy.read_timeout, Duration::from_secs(120));
        assert_eq!(policy.request_timeout, Duration::from_secs(60));
        assert_eq!(policy.generation_timeout, Duration::from_secs(600));
    }

    #[test]
    fn empty_environment_keeps_defaults() {
        assert_eq!(
            RequestPolicy::from_lookup(lookup(&[])).expect("policy"),
            RequestPolicy::defaults()
        );
    }

    #[test]
    fn reads_every_override() {
        let policy = RequestPolicy::from_lookup(lookup(&[
            ("DUCKWEED_MAX_ATTEMPTS", "2"),
            ("DUCKWEED_RETRY_BASE_MS", "100"),
            ("DUCKWEED_RETRY_MAX_MS", "1000"),
            ("DUCKWEED_MIN_INTERVAL_MS", "0"),
            ("DUCKWEED_CONNECT_TIMEOUT_SECS", "5"),
            ("DUCKWEED_READ_TIMEOUT_SECS", "45"),
            ("DUCKWEED_REQUEST_TIMEOUT_SECS", "20"),
            ("DUCKWEED_GENERATION_TIMEOUT_SECS", "900"),
        ]))
        .expect("policy");
        assert_eq!(policy.max_attempts, 2);
        assert_eq!(policy.backoff_base, Duration::from_millis(100));
        assert_eq!(policy.backoff_max, Duration::from_millis(1000));
        assert_eq!(policy.min_interval, Duration::ZERO);
        assert_eq!(policy.connect_timeout, Duration::from_secs(5));
        assert_eq!(policy.read_timeout, Duration::from_secs(45));
        assert_eq!(policy.request_timeout, Duration::from_secs(20));
        assert_eq!(policy.generation_timeout, Duration::from_secs(900));
    }

    #[test]
    fn blank_values_are_ignored() {
        let policy =
            RequestPolicy::from_lookup(lookup(&[("DUCKWEED_MAX_ATTEMPTS", "  ")])).expect("policy");
        assert_eq!(policy.max_attempts, RequestPolicy::defaults().max_attempts);
    }

    #[test]
    fn rejects_unparsable_and_out_of_range_values() {
        for (name, value) in [
            ("DUCKWEED_MAX_ATTEMPTS", "many"),
            ("DUCKWEED_MAX_ATTEMPTS", "0"),
            ("DUCKWEED_MAX_ATTEMPTS", "11"),
            ("DUCKWEED_READ_TIMEOUT_SECS", "0"),
            ("DUCKWEED_GENERATION_TIMEOUT_SECS", "-1"),
            ("DUCKWEED_MIN_INTERVAL_MS", "60001"),
        ] {
            let pairs = [(name, value)];
            let error =
                RequestPolicy::from_lookup(lookup(&pairs)).expect_err("invalid value must fail");
            assert!(
                matches!(error, Error::Config(ref message) if message.contains(name)),
                "{name}={value} produced {error}"
            );
        }
    }

    #[test]
    fn rejects_backoff_base_above_max() {
        let error = RequestPolicy::from_lookup(lookup(&[
            ("DUCKWEED_RETRY_BASE_MS", "5000"),
            ("DUCKWEED_RETRY_MAX_MS", "1000"),
        ]))
        .expect_err("base above max must fail");
        assert!(matches!(error, Error::Config(_)), "{error}");
    }

    #[tokio::test]
    async fn throttle_spaces_consecutive_calls() {
        let throttle = Throttle::default();
        let started = Instant::now();
        throttle.wait(Duration::from_millis(120)).await;
        throttle.wait(Duration::from_millis(120)).await;
        assert!(
            started.elapsed() >= Duration::from_millis(120),
            "second call returned after {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn throttle_is_a_no_op_when_disabled() {
        let throttle = Throttle::default();
        let started = Instant::now();
        throttle.wait(Duration::ZERO).await;
        throttle.wait(Duration::ZERO).await;
        assert!(started.elapsed() < Duration::from_millis(100));
    }
}
