//! Shared helpers for the three wire formats.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use crate::policy::{ceil_secs, Throttle};
use crate::sse::{SseDecoder, SseEvent};
use crate::{
    Error, EventStream, RequestPolicy, Result, ThinkingFallback, ThinkingFallbackKind,
    ThinkingLevel, TimeoutKind,
};
use futures_util::StreamExt;
use serde_json::Value;
use tokio::time::Instant;

/// Hard wall-clock limit for one request; retries and backoff waits count
/// against it.
#[derive(Clone, Copy)]
pub(crate) struct Deadline {
    pub at: Instant,
    pub kind: TimeoutKind,
    pub seconds: u64,
}

impl Deadline {
    pub(crate) fn after(timeout: Duration, kind: TimeoutKind) -> Self {
        Self {
            at: Instant::now() + timeout,
            kind,
            seconds: ceil_secs(timeout),
        }
    }

    pub(crate) fn error(&self) -> Error {
        Error::Timeout {
            kind: self.kind,
            seconds: self.seconds,
        }
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.at.saturating_duration_since(Instant::now())
    }

    pub(crate) fn expired(&self) -> bool {
        self.remaining().is_zero()
    }
}

/// Everything one request needs besides its own body and URL.
pub(crate) struct Call<'a> {
    pub http: &'a reqwest::Client,
    pub policy: &'a RequestPolicy,
    pub throttle: &'a Throttle,
    pub deadline: Option<Deadline>,
    /// Lowest ladder rung the endpoint has already accepted, shared by every
    /// call made from the same client. See [`Call::start_plan`].
    pub floor: &'a AtomicU8,
}

impl Call<'_> {
    /// Index of the first ladder plan to try, or `None` when no rung has been
    /// accepted yet.
    ///
    /// An endpoint rejects the same thinking configuration every single time, so
    /// after a fallback the successful rung is reused instead of paying for the
    /// rejected ones again on every round.
    pub(crate) fn start_plan(&self) -> Option<usize> {
        match self.floor.load(Ordering::Relaxed) {
            u8::MAX => None,
            index => Some(usize::from(index)),
        }
    }

    /// Remember which ladder rung worked, keeping only the lowest index seen.
    pub(crate) fn remember_plan(&self, index: usize) {
        let Ok(index) = u8::try_from(index) else {
            return;
        };
        self.floor.fetch_min(index, Ordering::Relaxed);
    }
}

/// What the endpoint complained about when it refused a thinking configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThinkingRejection {
    /// The requested level (effort value) is not one this model accepts.
    Level,
    /// The protocol itself is unsupported on this model, so trying other levels
    /// of the same protocol would fail identically.
    Protocol,
}

/// Classify an error as a thinking-configuration rejection.
///
/// Only 400/422 qualify: other statuses are about auth, routing or load, and
/// re-sending them with less reasoning cannot help. The message check is
/// deliberately generous — every vendor words the rejection differently
/// (`reasoning_effort`, `reasoning.effort`, `thinking.budget_tokens`,
/// `output_config.effort`, …) — and a mismatch only costs one failed retry,
/// while a miss would leave the user with an unactionable error.
pub(crate) fn thinking_rejection(error: &Error) -> Option<ThinkingRejection> {
    let Error::Api { status, message } = error else {
        return None;
    };
    if !matches!(status, 400 | 422) {
        return None;
    }
    let message = message.to_ascii_lowercase();
    // Protocol-level refusals name the mode, not a value.
    if ["adaptive", "budget_tokens", "thinking.type"]
        .iter()
        .any(|needle| message.contains(needle))
    {
        return Some(ThinkingRejection::Protocol);
    }
    if ["effort", "reasoning", "thinking"]
        .iter()
        .any(|needle| message.contains(needle))
    {
        return Some(ThinkingRejection::Level);
    }
    None
}

/// Send a request whose only thinking knob is the level, retrying one step
/// weaker each time the endpoint rejects it.
///
/// Returns the response plus the fallback notice to surface in the stream, so
/// the UI can say what the request actually ran with.
pub(crate) async fn send_with_level_fallback<F>(
    call: &Call<'_>,
    requested: ThinkingLevel,
    urls: &[String],
    build: F,
) -> Result<(reqwest::Response, Option<ThinkingFallback>)>
where
    F: Fn(ThinkingLevel, &str) -> reqwest::RequestBuilder,
{
    // `reasoning_effort` only has the level dimension, so the ladder is simply
    // the levels from the requested one down to off.
    let ladder: Vec<ThinkingLevel> =
        std::iter::successors(Some(requested), |level| level.next_weaker()).collect();
    let mut index = call.start_plan().unwrap_or(0).min(ladder.len() - 1);
    // Only a rejection seen in *this* call is news: a level remembered from an
    // earlier request is not renegotiated, so it must not be announced again.
    let mut rejected = false;
    loop {
        let level = ladder[index];
        match send_with_retry(call, urls, |url| build(level, url)).await {
            Ok(response) => {
                call.remember_plan(index);
                let fallback = rejected.then_some(ThinkingFallback {
                    requested,
                    effective: level,
                    kind: ThinkingFallbackKind::Level,
                });
                return Ok((response, fallback));
            }
            Err(error) if thinking_rejection(&error).is_some() && index + 1 < ladder.len() => {
                index += 1;
                rejected = true;
            }
            Err(error) => return Err(error),
        }
    }
}

/// One failed attempt: the error plus any wait the server asked for.
struct Attempt {
    error: Error,
    retry_after: Option<Duration>,
}

/// Send one request; non-2xx responses become readable API errors and
/// transport failures are classified into the phase that timed out.
async fn send(
    request: reqwest::RequestBuilder,
    policy: &RequestPolicy,
) -> std::result::Result<reqwest::Response, Attempt> {
    let response = request.send().await.map_err(|error| Attempt {
        error: classify_transport(error, policy),
        retry_after: None,
    })?;
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = parse_retry_after(response.headers());
    let body = response.text().await.unwrap_or_default();
    Err(Attempt {
        error: Error::Api {
            status: status.as_u16(),
            message: api_error_message(&body),
        },
        retry_after,
    })
}

/// Try the candidate URLs in order, then retry transient failures with
/// exponential backoff.
///
/// URL fallback and retry are two different concerns: a path-ish status
/// (400/404/405/415) or a transport failure moves on to the next candidate,
/// while a rate limit or server error waits and starts again from the first
/// candidate. Authentication and other permanent errors stop immediately.
pub(crate) async fn send_with_retry<F>(
    call: &Call<'_>,
    urls: &[String],
    build: F,
) -> Result<reqwest::Response>
where
    F: Fn(&str) -> reqwest::RequestBuilder,
{
    let policy = call.policy;
    let max_attempts = policy.max_attempts.max(1);
    let mut last: Option<Attempt> = None;
    let mut note: Option<String> = None;

    for attempt in 1..=max_attempts {
        for url in urls {
            if let Some(deadline) = call.deadline {
                if deadline.expired() {
                    return Err(deadline.error());
                }
            }
            call.throttle.wait(policy.min_interval).await;
            match send(build(url), policy).await {
                Ok(response) => return Ok(response),
                Err(failure) => {
                    let next_url = url_fallback(&failure.error);
                    last = Some(failure);
                    if !next_url {
                        break;
                    }
                }
            }
        }

        let Some(failure) = last.as_ref() else {
            break;
        };
        if !failure.error.is_retryable() || attempt >= max_attempts {
            break;
        }
        let wait = backoff_delay(policy, attempt, failure.retry_after);
        if let Some(deadline) = call.deadline {
            if wait > deadline.remaining() {
                note = Some(format!(
                    "重试需等待 {} 秒，已超过剩余时间，放弃重试",
                    wait.as_secs()
                ));
                break;
            }
        }
        tokio::time::sleep(wait).await;
    }

    Err(finalize(last, urls, note))
}

fn finalize(last: Option<Attempt>, urls: &[String], note: Option<String>) -> Error {
    let Some(failure) = last else {
        return Error::Protocol("没有可用的端点候选".into());
    };
    match failure.error {
        Error::Api { status, message } => {
            let mut message = format!("{message}（已尝试：{}）", urls.join(" , "));
            if let Some(note) = note {
                message.push_str(&format!("（{note}）"));
            }
            Error::Api { status, message }
        }
        other => other,
    }
}

/// Whether the next candidate URL is worth trying for this failure.
fn url_fallback(error: &Error) -> bool {
    // A rejected thinking configuration is a property of the request body, not
    // of the path, so the other candidate URL would fail the same way. Let the
    // fallback ladder handle it instead of spending a second round-trip.
    if thinking_rejection(error).is_some() {
        return false;
    }
    match error {
        Error::Api { status, .. } => matches!(status, 400 | 404 | 405 | 415),
        // A transport failure can be specific to one path (proxy, gateway
        // routing), so the remaining candidates are still worth a try.
        _ => true,
    }
}

/// Exponential backoff with jitter; a server `Retry-After` wins over the curve.
pub(crate) fn backoff_delay(
    policy: &RequestPolicy,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after;
    }
    let shift = attempt.saturating_sub(1).min(16);
    let base = policy.backoff_base.saturating_mul(1u32 << shift);
    jitter(base.min(policy.backoff_max))
}

/// Spread a wait over the upper half of its window so several clients that
/// failed together do not all wake up at the same instant.
///
/// The offset comes from the wall clock instead of a random number generator:
/// it only needs to decorrelate retries, and this keeps the crate free of an
/// extra dependency.
fn jitter(delay: Duration) -> Duration {
    if delay.is_zero() {
        return delay;
    }
    let half = delay / 2;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::from(elapsed.subsec_nanos()))
        .unwrap_or(0);
    let span = u64::try_from(half.as_nanos()).unwrap_or(u64::MAX);
    half + Duration::from_nanos(nanos % (span + 1))
}

/// Read the `Retry-After` delta-seconds form; an HTTP-date falls back to the
/// normal backoff curve.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Turn a reqwest failure into the timeout phase it belongs to; everything
/// else stays a transport error.
pub(crate) fn classify_transport(error: reqwest::Error, policy: &RequestPolicy) -> Error {
    if !error.is_timeout() {
        return Error::Http(error);
    }
    if error.is_connect() {
        Error::Timeout {
            kind: TimeoutKind::Connect,
            seconds: ceil_secs(policy.connect_timeout),
        }
    } else {
        Error::Timeout {
            kind: TimeoutKind::Read,
            seconds: ceil_secs(policy.read_timeout),
        }
    }
}

fn api_error_message(body: &str) -> String {
    if body.trim().is_empty() {
        return "(empty response body)".to_string();
    }
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(message) = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
        {
            return truncate(message, 1200);
        }
    }
    truncate(body, 1200)
}

/// Decode a streaming HTTP response body into SSE events.
pub(crate) fn sse_events(
    response: reqwest::Response,
    policy: &RequestPolicy,
) -> futures_util::stream::BoxStream<'static, Result<SseEvent>> {
    let policy = policy.clone();
    Box::pin(async_stream::try_stream! {
        let mut bytes = response.bytes_stream();
        let mut decoder = SseDecoder::new();
        while let Some(chunk) = bytes.next().await {
            let chunk = chunk.map_err(|error| classify_transport(error, &policy))?;
            for event in decoder.push(&chunk) {
                yield event;
            }
        }
        if let Some(event) = decoder.finish() {
            yield event;
        }
    })
}

/// Cut a generation off at `deadline`; whatever was already streamed stays
/// with the caller and the stream then ends with a timeout error.
pub(crate) fn with_deadline(mut stream: EventStream, deadline: Deadline) -> EventStream {
    Box::pin(async_stream::try_stream! {
        loop {
            match tokio::time::timeout_at(deadline.at, stream.next()).await {
                Ok(Some(item)) => yield item?,
                Ok(None) => break,
                Err(_) => Err(deadline.error())?,
            }
        }
    })
}

/// Build the endpoint URL for an OpenAI-style API (test helper).
#[cfg(test)]
pub(crate) fn openai_endpoint(base: &str, suffix: &str) -> String {
    let base = ensure_openai_v1(base);
    format!("{}/{}", base, suffix.trim_start_matches('/'))
}

/// Candidate endpoints for an OpenAI-style operation.
///
/// For a base with a custom path prefix (e.g. https://gateway.example.com/zen/go)
/// we try both the prefixed form and the prefixed /v1 form, because gateways
/// differ on whether the version segment is part of the user-supplied prefix.
pub(crate) fn openai_candidates(base: &str, suffix: &str) -> Vec<String> {
    let trimmed = base.trim().trim_end_matches('/');
    let suffix = suffix.trim_start_matches('/');
    let mut urls = Vec::new();
    if !has_path(trimmed) {
        urls.push(format!("{trimmed}/v1/{suffix}"));
        urls.push(format!("{trimmed}/{suffix}"));
    } else if let Some(root) = trimmed.strip_suffix("/v1") {
        urls.push(format!("{trimmed}/{suffix}"));
        urls.push(format!("{root}/{suffix}"));
    } else {
        urls.push(format!("{trimmed}/{suffix}"));
        urls.push(format!("{trimmed}/v1/{suffix}"));
    }
    dedup(urls)
}

#[cfg(test)]
fn ensure_openai_v1(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if has_path(base) {
        base.to_string()
    } else {
        format!("{base}/v1")
    }
}

/// Build the endpoint URL for Anthropic Messages (test helper).
#[cfg(test)]
pub(crate) fn anthropic_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/v1/messages") || base.ends_with("/messages") {
        return base.to_string();
    }
    if !has_path(base) {
        return format!("{base}/v1/messages");
    }
    if base.ends_with("/v1") {
        return format!("{base}/messages");
    }
    format!("{base}/v1/messages")
}

/// Candidate endpoints for Anthropic Messages, with and without /v1.
pub(crate) fn anthropic_candidates(base: &str) -> Vec<String> {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with("/messages") {
        let mut urls = vec![trimmed.to_string()];
        if let Some(root) = trimmed.strip_suffix("/v1/messages") {
            urls.push(format!("{root}/messages"));
        } else if let Some(root) = trimmed.strip_suffix("/messages") {
            urls.push(format!("{root}/v1/messages"));
        }
        return dedup(urls);
    }
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    dedup(vec![
        format!("{root}/v1/messages"),
        format!("{root}/messages"),
    ])
}

/// Build the endpoint URL for the Anthropic models list (test helper).
#[cfg(test)]
pub(crate) fn anthropic_models_endpoint(base: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    if base.ends_with("/v1/messages") {
        return format!("{}/models", base.trim_end_matches("/messages"));
    }
    if base.ends_with("/v1/models") || base.ends_with("/models") {
        return base.to_string();
    }
    if !has_path(base) {
        return format!("{base}/v1/models");
    }
    if base.ends_with("/v1") {
        return format!("{base}/models");
    }
    format!("{base}/v1/models")
}

/// Candidate model-list endpoints for Anthropic-style APIs, with and without /v1.
pub(crate) fn anthropic_model_candidates(base: &str) -> Vec<String> {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.ends_with("/models") {
        return vec![trimmed.to_string()];
    }
    let root = if let Some(root) = trimmed.strip_suffix("/v1/messages") {
        root
    } else if let Some(root) = trimmed.strip_suffix("/messages") {
        root
    } else {
        trimmed.strip_suffix("/v1").unwrap_or(trimmed)
    };
    dedup(vec![format!("{root}/v1/models"), format!("{root}/models")])
}

fn dedup(urls: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for url in urls {
        if !out.contains(&url) {
            out.push(url);
        }
    }
    out
}

fn has_path(url: &str) -> bool {
    match url.find("://") {
        Some(index) => {
            let rest = &url[index + 3..];
            match rest.find('/') {
                Some(position) => rest.len() > position + 1,
                None => false,
            }
        }
        None => false,
    }
}

/// Truncate a string without breaking UTF-8.
pub(crate) fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Fetch model IDs from an OpenAI-compatible models endpoint.
pub(crate) async fn list_openai_models(
    call: &Call<'_>,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>> {
    let urls = openai_candidates(base_url, "models");
    let response = send_with_retry(call, &urls, |url| {
        call.http
            .get(url)
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
    })
    .await?;
    let value: Value = response.json().await?;
    Ok(parse_model_ids(&value))
}

/// Fetch model IDs from the Anthropic models endpoint.
pub(crate) async fn list_anthropic_models(
    call: &Call<'_>,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<String>> {
    let urls = anthropic_model_candidates(base_url);
    let response = send_with_retry(call, &urls, |url| {
        call.http
            .get(url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
    })
    .await?;
    let value: Value = response.json().await?;
    Ok(parse_model_ids(&value))
}

/// Parse model IDs from common list shapes.
pub(crate) fn parse_model_ids(value: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    for key in ["data", "models"] {
        if let Some(items) = value.get(key).and_then(Value::as_array) {
            for item in items {
                if let Some(id) = item
                    .get("id")
                    .and_then(Value::as_str)
                    .or_else(|| item.get("name").and_then(Value::as_str))
                {
                    if !id.is_empty() {
                        ids.push(id.to_string());
                    }
                }
            }
        }
    }
    ids.sort();
    ids.dedup();
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> RequestPolicy {
        RequestPolicy {
            max_attempts: 4,
            backoff_base: Duration::from_millis(500),
            backoff_max: Duration::from_secs(30),
            min_interval: Duration::ZERO,
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(120),
            request_timeout: Duration::from_secs(60),
            generation_timeout: Duration::from_secs(600),
        }
    }

    #[test]
    fn openai_endpoint_adds_v1_for_bare_host() {
        assert_eq!(
            openai_endpoint("https://api.deepseek.com", "chat/completions"),
            "https://api.deepseek.com/v1/chat/completions"
        );
    }

    #[test]
    fn openai_endpoint_keeps_existing_v1() {
        assert_eq!(
            openai_endpoint("https://api.openai.com/v1/", "responses"),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn openai_candidates_include_v1_for_custom_prefix() {
        let urls = openai_candidates("https://opencode.ai/zen/go", "models");
        assert_eq!(urls[0], "https://opencode.ai/zen/go/models");
        assert_eq!(urls[1], "https://opencode.ai/zen/go/v1/models");
    }

    #[test]
    fn openai_candidates_versioned_base_also_tries_without_v1() {
        let urls = openai_candidates("https://api.openai.com/v1", "models");
        assert_eq!(
            urls,
            vec![
                "https://api.openai.com/v1/models".to_string(),
                "https://api.openai.com/models".to_string()
            ]
        );
    }

    #[test]
    fn anthropic_candidates_cover_both_versions() {
        assert_eq!(
            anthropic_candidates("https://api.anthropic.com"),
            vec![
                "https://api.anthropic.com/v1/messages".to_string(),
                "https://api.anthropic.com/messages".to_string()
            ]
        );
        assert_eq!(
            anthropic_candidates("https://api.anthropic.com/v1"),
            vec![
                "https://api.anthropic.com/v1/messages".to_string(),
                "https://api.anthropic.com/messages".to_string()
            ]
        );
        assert_eq!(
            anthropic_candidates("https://api.deepseek.com/anthropic"),
            vec![
                "https://api.deepseek.com/anthropic/v1/messages".to_string(),
                "https://api.deepseek.com/anthropic/messages".to_string()
            ]
        );
    }

    #[test]
    fn anthropic_model_candidates_cover_both_versions() {
        assert_eq!(
            anthropic_model_candidates("https://api.anthropic.com/v1"),
            vec![
                "https://api.anthropic.com/v1/models".to_string(),
                "https://api.anthropic.com/models".to_string()
            ]
        );
        assert_eq!(
            anthropic_model_candidates("https://api.deepseek.com/anthropic"),
            vec![
                "https://api.deepseek.com/anthropic/v1/models".to_string(),
                "https://api.deepseek.com/anthropic/models".to_string()
            ]
        );
    }

    #[test]
    fn openai_candidates_bare_host_falls_back_without_v1() {
        let urls = openai_candidates("https://api.deepseek.com", "responses");
        assert_eq!(urls[0], "https://api.deepseek.com/v1/responses");
        assert_eq!(urls[1], "https://api.deepseek.com/responses");
    }

    #[test]
    fn anthropic_endpoint_variants() {
        assert_eq!(
            anthropic_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_endpoint("https://api.anthropic.com/v1"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            anthropic_endpoint("https://gateway.example.com/anthropic"),
            "https://gateway.example.com/anthropic/v1/messages"
        );
    }

    #[test]
    fn anthropic_models_endpoint_variants() {
        assert_eq!(
            anthropic_models_endpoint("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            anthropic_models_endpoint("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/models"
        );
        assert_eq!(
            anthropic_models_endpoint("https://proxy.example.com/anthropic"),
            "https://proxy.example.com/anthropic/v1/models"
        );
    }

    #[test]
    fn parses_model_ids() {
        let value: Value = serde_json::from_str(
            r#"{"data":[{"id":"model-b"},{"id":"model-a"},{"id":"model-a"}]}"#,
        )
        .unwrap();
        assert_eq!(parse_model_ids(&value), vec!["model-a", "model-b"]);
    }

    #[test]
    fn truncate_is_utf8_safe() {
        assert_eq!(truncate("你好世界", 2), "你好…");
        assert_eq!(truncate("ok", 4), "ok");
    }

    #[test]
    fn backoff_doubles_and_stays_inside_the_jitter_window() {
        let policy = policy();
        let first = backoff_delay(&policy, 1, None);
        assert!(
            first >= Duration::from_millis(250) && first <= Duration::from_millis(500),
            "first wait {first:?}"
        );
        let second = backoff_delay(&policy, 2, None);
        assert!(
            second >= Duration::from_millis(500) && second <= Duration::from_millis(1000),
            "second wait {second:?}"
        );
        let late = backoff_delay(&policy, 12, None);
        assert!(
            late >= Duration::from_secs(15) && late <= Duration::from_secs(30),
            "capped wait {late:?}"
        );
    }

    #[test]
    fn retry_after_overrides_the_backoff_curve() {
        let wait = backoff_delay(&policy(), 1, Some(Duration::from_secs(7)));
        assert_eq!(wait, Duration::from_secs(7));
    }

    #[test]
    fn zero_backoff_stays_zero() {
        let mut policy = policy();
        policy.backoff_base = Duration::ZERO;
        policy.backoff_max = Duration::ZERO;
        assert_eq!(backoff_delay(&policy, 3, None), Duration::ZERO);
    }

    #[test]
    fn only_path_and_transport_failures_try_the_next_url() {
        for status in [400, 404, 405, 415] {
            let error = Error::Api {
                status,
                message: String::new(),
            };
            assert!(url_fallback(&error), "status {status} should fall back");
        }
        for status in [401, 403, 429, 500] {
            let error = Error::Api {
                status,
                message: String::new(),
            };
            assert!(!url_fallback(&error), "status {status} must not fall back");
        }
        assert!(url_fallback(&Error::Timeout {
            kind: TimeoutKind::Connect,
            seconds: 30,
        }));
    }

    #[test]
    fn parses_retry_after_seconds_only() {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, "12".parse().expect("value"));
        assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(12)));

        headers.insert(
            reqwest::header::RETRY_AFTER,
            "Wed, 21 Oct 2015 07:28:00 GMT".parse().expect("value"),
        );
        assert_eq!(parse_retry_after(&headers), None);

        assert_eq!(parse_retry_after(&reqwest::header::HeaderMap::new()), None);
    }

    #[test]
    fn deadline_reports_remaining_time_and_expiry() {
        let deadline = Deadline::after(Duration::from_secs(600), TimeoutKind::Generation);
        assert!(!deadline.expired());
        assert!(deadline.remaining() <= Duration::from_secs(600));
        assert_eq!(deadline.error().to_string(), "生成超时（600 秒）");

        let expired = Deadline::after(Duration::ZERO, TimeoutKind::Request);
        assert!(expired.expired());
    }
}
