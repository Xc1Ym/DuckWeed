//! Provider-agnostic streaming LLM client for the Duckweed harness.
//!
//! Three wire formats are supported:
//! - OpenAI Chat Completions.
//! - OpenAI Responses.
//! - Anthropic Messages.
//!
//! The client streams text deltas and optional token usage back to the caller.
//! Requests are rate limited, retried with exponential backoff and bounded by
//! connect, read and generation timeouts; see [`RequestPolicy`].

pub mod error;
pub mod policy;
pub mod sse;
pub mod types;

mod provider;

pub use error::{Error, Result, TimeoutKind};
pub use policy::RequestPolicy;
pub use sse::{SseDecoder, SseEvent};
pub use types::{
    ApiFormat, EventStream, Message, Reasoning, Role, StreamEvent, ThinkingFallback,
    ThinkingFallbackKind, ThinkingLevel, TokenUsage, ToolCall, ToolDefinition,
};

use std::sync::atomic::AtomicU8;
use std::sync::Arc;

use policy::Throttle;
use provider::common::{Call, Deadline};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

/// Configuration for one LLM endpoint.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    pub api_format: ApiFormat,
    /// Base URL as entered by the user. A bare host gets /v1 appended for
    /// OpenAI-style APIs; Anthropic gets /v1/messages.
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    /// Optional system prompt (used as instructions for Responses, as system
    /// for Anthropic, or as a prepended system message for Chat).
    pub system: Option<String>,
    pub max_tokens: Option<u32>,
    /// Requested thinking / reasoning effort (provider-specific mapping).
    pub thinking: ThinkingLevel,
    /// Tools exposed to the model (empty disables tool calling).
    pub tools: Vec<ToolDefinition>,
}

impl ClientConfig {
    /// Same endpoint and conversation settings at another thinking level.
    ///
    /// Providers use it to rebuild a request body for a fallback retry; the
    /// clone is cheap next to the round-trip it replaces.
    pub fn with_thinking(&self, thinking: ThinkingLevel) -> Self {
        let mut config = self.clone();
        config.thinking = thinking;
        config
    }
}

/// Stable per-process session identifier used by gateways that request one.
fn session_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("duckweed-{}-{nanos}", std::process::id())
}

/// Vendor-required request headers plus optional user-supplied extras.
///
/// DUCKWEED_EXTRA_HEADERS accepts semicolon-separated "Name: Value" pairs.
fn default_headers(config: &ClientConfig) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if config.base_url.to_lowercase().contains("opencode.ai") {
        if let Ok(value) = HeaderValue::from_str(&session_id()) {
            headers.insert("x-opencode-session", value);
        }
    }
    if let Ok(extra) = std::env::var("DUCKWEED_EXTRA_HEADERS") {
        for pair in extra.split(';') {
            let Some((name, value)) = pair.split_once(':') else {
                continue;
            };
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() {
                continue;
            }
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(name.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                headers.insert(name, value);
            }
        }
    }
    headers
}

/// A thin HTTP client bound to one provider configuration.
#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: ClientConfig,
    policy: RequestPolicy,
    throttle: Throttle,
    /// Weakest thinking level this endpoint accepted. Shared by clones (main
    /// agent and sub-agents) so a rejected level costs one round-trip, not one
    /// per request. Rebuilt when the user changes `/think`.
    floor: Arc<AtomicU8>,
}

impl LlmClient {
    /// Build a client whose transport behaviour comes from `DUCKWEED_*`
    /// environment variables (see [`RequestPolicy::from_env`]).
    pub fn new(config: ClientConfig) -> Result<Self> {
        Self::with_policy(config, RequestPolicy::from_env()?)
    }

    /// Build a client with an explicit retry / timeout policy.
    pub fn with_policy(config: ClientConfig, policy: RequestPolicy) -> Result<Self> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("duckweed-harness-llm/", env!("CARGO_PKG_VERSION")))
            .default_headers(default_headers(&config))
            .connect_timeout(policy.connect_timeout)
            .read_timeout(policy.read_timeout)
            .build()?;
        Ok(Self {
            http,
            config,
            policy,
            throttle: Throttle::default(),
            // u8::MAX decodes to `None`: nothing has been accepted yet.
            floor: Arc::new(AtomicU8::new(u8::MAX)),
        })
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Rebuild the client with a new configuration, keeping the thinking level
    /// this endpoint already accepted.
    ///
    /// Used when only the system prompt or the tool list changed: the level is
    /// part of the endpoint's capabilities, not of the new configuration, so a
    /// rejected level must not be renegotiated on every message. Changing the
    /// level itself deliberately starts from scratch.
    pub fn rebuild(&self, config: ClientConfig) -> Result<Self> {
        // Reuse the floor only for the same endpoint and level; a different
        // model may well accept more thinking than the old one did.
        let keeps_level = config.thinking == self.config.thinking
            && config.model == self.config.model
            && config.base_url == self.config.base_url;
        let mut client = Self::with_policy(config, self.policy.clone())?;
        if keeps_level {
            client.floor = Arc::clone(&self.floor);
        }
        Ok(client)
    }

    pub fn policy(&self) -> &RequestPolicy {
        &self.policy
    }

    fn call(&self, deadline: Option<Deadline>) -> Call<'_> {
        Call {
            http: &self.http,
            policy: &self.policy,
            throttle: &self.throttle,
            deadline,
            floor: &self.floor,
        }
    }

    /// Fetch the model IDs supported by the configured endpoint.
    pub async fn list_models(&self) -> Result<Vec<String>> {
        let call = self.call(Some(Deadline::after(
            self.policy.request_timeout,
            TimeoutKind::Request,
        )));
        match self.config.api_format {
            ApiFormat::OpenAiChat | ApiFormat::OpenAiResponses => {
                provider::common::list_openai_models(
                    &call,
                    &self.config.base_url,
                    &self.config.api_key,
                )
                .await
            }
            ApiFormat::Anthropic => {
                provider::common::list_anthropic_models(
                    &call,
                    &self.config.base_url,
                    &self.config.api_key,
                )
                .await
            }
        }
    }

    /// Start a streaming completion for the given conversation history.
    ///
    /// The whole call — retries and backoff included — is bounded by
    /// `policy.generation_timeout`; when it runs out the stream ends with
    /// [`Error::Timeout`] instead of being retried.
    pub async fn stream_chat(&self, messages: &[Message]) -> Result<EventStream> {
        let history = messages.to_vec();
        let config = &self.config;
        let deadline = Deadline::after(self.policy.generation_timeout, TimeoutKind::Generation);
        let call = self.call(Some(deadline));
        let stream = match config.api_format {
            ApiFormat::OpenAiChat => provider::openai_chat::stream(&call, config, &history).await?,
            ApiFormat::OpenAiResponses => {
                // OpenCode's Responses endpoint is a translated compatibility layer:
                // multi-round tool conversations intermittently 404 there, while the
                // Chat Completions path handles tools reliably. Keep Responses for
                // plain chat, but use the Chat path whenever tools are enabled.
                if !config.tools.is_empty()
                    && config.base_url.to_lowercase().contains("opencode.ai")
                {
                    provider::openai_chat::stream(&call, config, &history).await?
                } else {
                    provider::openai_responses::stream(&call, config, &history).await?
                }
            }
            ApiFormat::Anthropic => provider::anthropic::stream(&call, config, &history).await?,
        };
        Ok(provider::common::with_deadline(stream, deadline))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn config(base_url: &str) -> ClientConfig {
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: base_url.into(),
            api_key: "k".into(),
            model: "m".into(),
            system: None,
            max_tokens: None,
            thinking: crate::ThinkingLevel::Off,
            tools: Vec::new(),
        }
    }

    #[test]
    fn opencode_base_gets_session_header() {
        let headers = default_headers(&config("https://opencode.ai/zen/go"));
        assert!(headers.contains_key("x-opencode-session"));
    }

    #[test]
    fn other_bases_do_not_get_session_header() {
        let headers = default_headers(&config("https://api.openai.com/v1"));
        assert!(!headers.contains_key("x-opencode-session"));
    }

    #[test]
    fn client_builds_without_network() {
        let client =
            LlmClient::with_policy(config("http://127.0.0.1:1/v1"), RequestPolicy::defaults())
                .expect("client");
        assert_eq!(client.config().model, "m");
        assert_eq!(client.policy().generation_timeout, Duration::from_secs(600));
    }
}
