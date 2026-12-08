//! Error type shared by the harness LLM client.

/// Which phase of a request ran out of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeoutKind {
    /// 建立连接阶段超时。
    Connect,
    /// 等待响应头或整个非流式请求超时。
    Request,
    /// 流式读取阶段：连续一段时间没有收到新数据。
    Read,
    /// 单次生成超过总时长上限。
    Generation,
}

impl TimeoutKind {
    /// 用户可见的中文名称。
    pub fn label(self) -> &'static str {
        match self {
            TimeoutKind::Connect => "连接",
            TimeoutKind::Request => "请求",
            TimeoutKind::Read => "读取",
            TimeoutKind::Generation => "生成",
        }
    }
}

/// Errors surfaced while talking to an LLM endpoint.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("API error (HTTP {status}): {message}")]
    Api { status: u16, message: String },

    #[error("failed to decode JSON: {0}")]
    Json(#[from] serde_json::Error),

    #[error("protocol error: {0}")]
    Protocol(String),

    /// 请求在某个阶段超时。`Generation` 表示单次生成的总时长已用尽。
    #[error("{}超时（{} 秒）", .kind.label(), .seconds)]
    Timeout { kind: TimeoutKind, seconds: u64 },

    /// 环境变量或调用方传入的配置无效。
    #[error("配置无效：{0}")]
    Config(String),
}

impl Error {
    /// Whether sending the same request again could plausibly succeed.
    ///
    /// A generation deadline is never retryable: the caller asked for a hard
    /// cut-off, and re-running would silently exceed it.
    pub fn is_retryable(&self) -> bool {
        match self {
            Error::Http(error) => error.is_timeout() || error.is_connect(),
            Error::Api { status, .. } => {
                matches!(status, 408 | 429) || (500..=599).contains(status)
            }
            Error::Timeout { kind, .. } => *kind != TimeoutKind::Generation,
            Error::Json(_) | Error::Protocol(_) | Error::Config(_) => false,
        }
    }

    /// Whether the endpoint rejected the request because the conversation does
    /// not fit in the model's context window.
    ///
    /// This is a provider-agnostic classification on purpose: every vendor
    /// words the rejection differently and some report it as a byte-size limit
    /// (HTTP 413), so per-provider parsing would leave gaps. Callers use it to
    /// compact and retry instead of failing the turn.
    pub fn is_context_overflow(&self) -> bool {
        match self {
            Error::Api { status, message } => is_context_overflow_body(*status, message),
            _ => false,
        }
    }

    /// The model window the endpoint named in an overflow error, when present.
    ///
    /// Used to learn the real window for models the configuration does not
    /// describe; a wrong guess only shifts the next compaction point.
    pub fn context_window_hint(&self) -> Option<u64> {
        match self {
            Error::Api { message, .. } => context_window_hint(message),
            _ => None,
        }
    }
}

/// Error fragments that mean "the prompt is larger than the model window".
///
/// Kept as plain substrings instead of regexes: the list is reviewed by hand
/// and a miss only costs one un-recovered error, while a false positive would
/// compact a conversation that was fine.
const OVERFLOW_MARKERS: &[&str] = &[
    "prompt is too long",
    "prompt too long",
    "prompt exceeds max length",
    "request_too_large",
    "request too large",
    "exceeds the context window",
    "context window exceeded",
    "context window exceeds",
    "context_length_exceeded",
    "context length exceeded",
    "maximum context length",
    "maximum prompt length",
    "prompt token count",
    "maximum allowed input length",
    "exceeds the maximum number of tokens",
    "exceeds the maximum size",
    "input is too long for requested model",
    "input is too long",
    "longer than the model's context length",
    "reduce the length of the messages",
    "exceeds the available context size",
    "greater than the context length",
    "configured context size is",
    "model_context_window_exceeded",
    "range of input length should be",
    "decoded body exceeds",
    "token limit exceeded",
    "exceeded model token limit",
    "too large for model with",
];

/// Fragments that point at throttling or availability, never at context size.
const NON_OVERFLOW_MARKERS: &[&str] = &["rate limit", "too many requests", "throttl", "quota"];

fn is_context_overflow_body(status: u16, message: &str) -> bool {
    // A 413 is a request-size limit even when the body is empty: the only way
    // to send it is a smaller prompt.
    if status == 413 {
        return true;
    }
    if !matches!(status, 400 | 422) {
        return false;
    }
    let text = message.to_ascii_lowercase();
    if NON_OVERFLOW_MARKERS
        .iter()
        .any(|marker| text.contains(marker))
    {
        return false;
    }
    // "Too many tokens" alone is usually a throttling message (Bedrock), so it
    // only counts when the text also names the context or the prompt.
    if text.contains("too many tokens") && !text.contains("context") && !text.contains("prompt") {
        return false;
    }
    OVERFLOW_MARKERS.iter().any(|marker| text.contains(marker))
}

/// Phrases that are followed by the window size in provider error messages.
const WINDOW_KEYS: &[&str] = &[
    "maximum context length",
    "maximum prompt length",
    "maximum allowed input length",
    "maximum number of tokens allowed",
    "configured context size is",
    "the context length of",
    "context length of",
    "context length is",
];

/// Extract a context-window size from an error message.
///
/// Only high-confidence shapes are parsed: the size must be a plausible token
/// count and appear directly after a phrase that names the window. Anything
/// else is ignored rather than guessed.
pub fn context_window_hint(message: &str) -> Option<u64> {
    let text = message.to_ascii_lowercase();
    for key in WINDOW_KEYS {
        if let Some(value) = number_after(&text, key) {
            return Some(value);
        }
    }
    // Anthropic: "prompt is too long: 213462 tokens > 200000 maximum".
    number_before(&text, "maximum").or_else(|| number_before(&text, "tokens >"))
}

fn plausible_window(value: u64) -> bool {
    (4_096..=20_000_000).contains(&value)
}

/// Parse the first number within the next 40 characters after `key`.
fn number_after(text: &str, key: &str) -> Option<u64> {
    let start = text.find(key)? + key.len();
    let tail: String = text[start.min(text.len())..].chars().take(40).collect();
    let mut digits = String::new();
    for ch in tail.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if ch == ',' && !digits.is_empty() {
            continue;
        } else if !digits.is_empty() {
            break;
        }
    }
    parse_window(&digits)
}

/// Parse the last number immediately before `key`.
fn number_before(text: &str, key: &str) -> Option<u64> {
    let index = text.find(key)?;
    let head = text[..index].trim_end();
    let mut start = 0;
    for (offset, ch) in head.char_indices().rev() {
        if !ch.is_ascii_digit() && ch != ',' {
            start = offset + ch.len_utf8();
            break;
        }
    }
    let digits: String = head[start..].chars().filter(|ch| *ch != ',').collect();
    parse_window(&digits)
}

fn parse_window(digits: &str) -> Option<u64> {
    let value = digits.parse::<u64>().ok()?;
    plausible_window(value).then_some(value)
}

/// Crate-wide result alias.
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_transient_api_statuses_only() {
        for status in [408, 429, 500, 502, 503, 504] {
            let error = Error::Api {
                status,
                message: String::new(),
            };
            assert!(error.is_retryable(), "status {status} should be retryable");
        }
        for status in [400, 401, 403, 404, 405, 415, 422] {
            let error = Error::Api {
                status,
                message: String::new(),
            };
            assert!(!error.is_retryable(), "status {status} must not retry");
        }
    }

    #[test]
    fn generation_deadline_is_final_but_read_stall_is_retryable() {
        assert!(!Error::Timeout {
            kind: TimeoutKind::Generation,
            seconds: 600,
        }
        .is_retryable());
        assert!(Error::Timeout {
            kind: TimeoutKind::Read,
            seconds: 120,
        }
        .is_retryable());
    }

    #[test]
    fn non_transport_failures_are_not_retryable() {
        assert!(!Error::Protocol("bad stream".into()).is_retryable());
        assert!(!Error::Config("bad env".into()).is_retryable());
    }

    #[test]
    fn timeout_message_names_the_phase() {
        let error = Error::Timeout {
            kind: TimeoutKind::Generation,
            seconds: 600,
        };
        assert_eq!(error.to_string(), "生成超时（600 秒）");
    }

    fn api(status: u16, message: &str) -> Error {
        Error::Api {
            status,
            message: message.to_string(),
        }
    }

    #[test]
    fn recognises_context_overflow_from_every_major_provider() {
        let messages = [
            "prompt is too long: 213462 tokens > 200000 maximum",
            "This model's maximum context length is 131072 tokens",
            "Your input exceeds the context window of this model",
            "Requested token count exceeds the model's maximum context length of 8192 tokens",
            "litellm.ContextWindowExceededError: Context Window exceeded for given call.",
            "Input length (265330) exceeds model's maximum context length (262144).",
            "The input token count (1196265) exceeds the maximum number of tokens allowed (1048575)",
            "This model's maximum prompt length is 131072 but the request contains 537812 tokens",
            "Please reduce the length of the messages or completion",
            "This endpoint's maximum context length is 65536 tokens. However, you requested about 70000 tokens",
            "The input (X tokens) is longer than the model's context length (Y tokens).",
            "the request exceeds the available context size, try increasing it",
            "tokens to keep from the initial prompt is greater than the context length",
            "prompt token count of 9000 exceeds the limit of 8192",
            "invalid params, context window exceeds limit",
            "Your request exceeded model token limit: 9000 (requested: 9000)",
            "Prompt has 9000 tokens, but the configured context size is 8192 tokens",
            "Range of input length should be [1, 8192]",
            "decoded body exceeds 50331648 bytes",
        ];
        for message in messages {
            assert!(
                api(400, message).is_context_overflow(),
                "must classify as overflow: {message}"
            );
        }
        assert!(api(413, "failed to parse request").is_context_overflow());
        assert!(api(413, "").is_context_overflow(), "413 is a size limit");
    }

    #[test]
    fn throttling_and_auth_errors_are_not_overflow() {
        for (status, message) in [
            (400, "Rate limit reached for requests"),
            (429, "Too many tokens, please wait before trying again"),
            (400, "Throttling error: Too many tokens, please wait"),
            (400, "Too many requests, slow down"),
            (401, "invalid api key"),
            (400, "unsupported parameter: temperature"),
            (500, "maximum context length is a server error"),
        ] {
            assert!(
                !api(status, message).is_context_overflow(),
                "must not classify as overflow: {message}"
            );
        }
    }

    #[test]
    fn reads_the_window_out_of_overflow_messages() {
        assert_eq!(
            api(400, "prompt is too long: 213462 tokens > 200000 maximum").context_window_hint(),
            Some(200_000)
        );
        assert_eq!(
            api(400, "This model's maximum context length is 131,072 tokens").context_window_hint(),
            Some(131_072)
        );
        assert_eq!(
            api(
                400,
                "The input token count (1196265) exceeds the maximum number of tokens allowed (1048575)"
            )
            .context_window_hint(),
            Some(1_048_575)
        );
        assert_eq!(
            api(
                400,
                "Prompt has 9000 tokens, but the configured context size is 8192 tokens"
            )
            .context_window_hint(),
            Some(8_192)
        );
        assert_eq!(
            api(
                400,
                "Input length (265330) exceeds model's maximum context length (262144)."
            )
            .context_window_hint(),
            Some(262_144)
        );
    }

    #[test]
    fn ignores_nameless_numbers_for_the_window() {
        assert_eq!(
            api(400, "Your input exceeds the context window of this model").context_window_hint(),
            None
        );
        assert_eq!(
            api(400, "request_too_large: 413").context_window_hint(),
            None,
            "status codes are not windows"
        );
        assert_eq!(
            api(400, "maximum context length exceeded by 12 tokens").context_window_hint(),
            None,
            "small deltas are not windows"
        );
    }
}
