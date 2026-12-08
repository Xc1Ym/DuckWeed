//! Shared conversation and streaming types.

use futures_util::stream::BoxStream;

/// Wire format of the configured endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiFormat {
    OpenAiChat,
    OpenAiResponses,
    Anthropic,
}

impl ApiFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            ApiFormat::OpenAiChat => "openai-chat",
            ApiFormat::OpenAiResponses => "openai-responses",
            ApiFormat::Anthropic => "anthropic",
        }
    }

    /// Inverse of [`ApiFormat::as_str`], for persisted sessions and configs.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "openai-chat" => Some(ApiFormat::OpenAiChat),
            "openai-responses" => Some(ApiFormat::OpenAiResponses),
            "anthropic" => Some(ApiFormat::Anthropic),
            _ => None,
        }
    }
}

/// Requested thinking / reasoning effort.
///
/// The variants are ordered from weakest to strongest, and the order drives the
/// automatic downgrade performed when an endpoint rejects a level it does not
/// implement (see [`ThinkingFallback`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ThinkingLevel {
    #[default]
    Off,
    Low,
    Medium,
    High,
    /// `xhigh`: extended effort for long-horizon work. Newer OpenAI models and
    /// most Claude models support it; older ones reject the value outright.
    Xhigh,
    /// `max`: unconstrained effort. Only some models accept it.
    Max,
}

impl ThinkingLevel {
    /// Every level, weakest first. Menus and tests iterate this instead of
    /// spelling the variants out again.
    pub const ALL: [ThinkingLevel; 6] = [
        ThinkingLevel::Off,
        ThinkingLevel::Low,
        ThinkingLevel::Medium,
        ThinkingLevel::High,
        ThinkingLevel::Xhigh,
        ThinkingLevel::Max,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "off" => Some(ThinkingLevel::Off),
            "low" => Some(ThinkingLevel::Low),
            "medium" => Some(ThinkingLevel::Medium),
            "high" => Some(ThinkingLevel::High),
            "xhigh" => Some(ThinkingLevel::Xhigh),
            "max" => Some(ThinkingLevel::Max),
            _ => None,
        }
    }

    /// Chinese label used by the CLI.
    pub fn label(self) -> &'static str {
        match self {
            ThinkingLevel::Off => "关闭",
            ThinkingLevel::Low => "低",
            ThinkingLevel::Medium => "中",
            ThinkingLevel::High => "高",
            ThinkingLevel::Xhigh => "极高",
            ThinkingLevel::Max => "最高",
        }
    }

    /// `reasoning_effort` / `reasoning.effort` / `output_config.effort` value.
    pub fn effort(self) -> Option<&'static str> {
        match self {
            ThinkingLevel::Off => None,
            ThinkingLevel::Low => Some("low"),
            ThinkingLevel::Medium => Some("medium"),
            ThinkingLevel::High => Some("high"),
            ThinkingLevel::Xhigh => Some("xhigh"),
            ThinkingLevel::Max => Some("max"),
        }
    }

    /// Anthropic `budget_tokens` for models that predate adaptive thinking.
    pub fn budget_tokens(self) -> Option<u32> {
        match self {
            ThinkingLevel::Off => None,
            ThinkingLevel::Low => Some(1024),
            ThinkingLevel::Medium => Some(4096),
            ThinkingLevel::High => Some(8192),
            ThinkingLevel::Xhigh => Some(16384),
            ThinkingLevel::Max => Some(32768),
        }
    }

    /// Whether thinking is requested at all.
    pub fn is_on(self) -> bool {
        self != ThinkingLevel::Off
    }

    /// Next weaker level, used when the endpoint rejects the requested one.
    pub fn next_weaker(self) -> Option<Self> {
        match self {
            ThinkingLevel::Off => None,
            ThinkingLevel::Low => Some(ThinkingLevel::Off),
            ThinkingLevel::Medium => Some(ThinkingLevel::Low),
            ThinkingLevel::High => Some(ThinkingLevel::Medium),
            ThinkingLevel::Xhigh => Some(ThinkingLevel::High),
            ThinkingLevel::Max => Some(ThinkingLevel::Xhigh),
        }
    }
}

/// Why a request ran with a weaker thinking configuration than asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThinkingFallbackKind {
    /// The endpoint does not know the requested effort value.
    Level,
    /// The endpoint rejected the thinking protocol itself (adaptive thinking,
    /// `budget_tokens`, …), so a compatible wire mode was used instead.
    Protocol,
}

/// The endpoint rejected the requested thinking configuration; the same request
/// was retried with a weaker one. Providers emit it before any content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThinkingFallback {
    pub requested: ThinkingLevel,
    /// Level actually used; [`ThinkingLevel::Off`] when thinking was dropped.
    pub effective: ThinkingLevel,
    pub kind: ThinkingFallbackKind,
}

/// Role of a conversation message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// One reasoning artifact produced by a thinking/reasoning model.
///
/// `text` is what may be shown to the user. `signature` (Anthropic thinking
/// signatures, OpenAI Responses `encrypted_content`) and `id` are opaque values
/// that must be echoed back verbatim so the provider can prove the reasoning
/// belongs to the same turn. Artifacts are tagged with the wire format that
/// produced them: an Anthropic signature is meaningless to OpenAI and vice
/// versa, so each provider only replays its own blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reasoning {
    /// Visible reasoning text or the provider's summary of it.
    pub text: String,
    /// Opaque signature / encrypted payload required for replay.
    pub signature: Option<String>,
    /// Provider item id (OpenAI Responses reasoning items).
    pub id: Option<String>,
    /// Wire format that produced this artifact.
    pub format: ApiFormat,
    /// Anthropic `redacted_thinking`: `text` is empty and `signature` carries
    /// the encrypted payload.
    pub redacted: bool,
}

impl Reasoning {
    /// Reasoning text without an opaque signature; it can be displayed but not
    /// replayed to a provider that requires a signature.
    pub fn new(format: ApiFormat, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            signature: None,
            id: None,
            format,
            redacted: false,
        }
    }

    /// Reasoning text plus the provider signature that authenticates it.
    pub fn signed(
        format: ApiFormat,
        text: impl Into<String>,
        signature: impl Into<String>,
    ) -> Self {
        Self {
            text: text.into(),
            signature: Some(signature.into()),
            id: None,
            format,
            redacted: false,
        }
    }

    /// An Anthropic `redacted_thinking` block: the payload replaces the text.
    pub fn redacted(format: ApiFormat, data: impl Into<String>) -> Self {
        Self {
            text: String::new(),
            signature: Some(data.into()),
            id: None,
            format,
            redacted: true,
        }
    }

    /// Whether the artifact carries the opaque data a provider needs to accept
    /// it in a later request.
    pub fn replayable(&self) -> bool {
        self.signature
            .as_deref()
            .is_some_and(|signature| !signature.is_empty())
    }
}

/// A tool call requested by the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// Raw JSON arguments string as produced by the model.
    pub arguments: String,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments: arguments.into(),
        }
    }
}

/// A tool exposed to the model.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl ToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            parameters,
        }
    }
}

/// One message in the conversation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub role: Role,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    /// Reasoning blocks produced alongside this assistant turn, in generation
    /// order. Other roles leave this empty.
    pub reasoning: Vec<Reasoning>,
}

impl Message {
    pub fn new(role: Role, content: impl Into<String>) -> Self {
        Self {
            role,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning: Vec::new(),
        }
    }

    pub fn assistant_tool_calls(calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: calls,
            tool_call_id: None,
            reasoning: Vec::new(),
        }
    }

    pub fn assistant_with_tool_calls(content: impl Into<String>, calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
            reasoning: Vec::new(),
        }
    }

    /// An assistant turn that also carries provider reasoning artifacts.
    pub fn assistant_turn(
        content: impl Into<String>,
        calls: Vec<ToolCall>,
        reasoning: Vec<Reasoning>,
    ) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
            reasoning,
        }
    }

    pub fn tool_result(call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            reasoning: Vec::new(),
        }
    }

    pub fn system(content: impl Into<String>) -> Self {
        Self::new(Role::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::new(Role::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::new(Role::Assistant, content)
    }
}

/// Token accounting reported by providers when available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

/// Incremental event produced by a streaming completion.
#[derive(Clone, Debug, PartialEq)]
pub enum StreamEvent {
    TextDelta(String),
    /// The endpoint refused the requested thinking level or protocol and the
    /// request was retried with a weaker one. Emitted before any content, never
    /// after a delta, and it is a UI notice rather than conversation content.
    ThinkingFallback(ThinkingFallback),
    /// One completed reasoning block, in generation order. Providers emit it as
    /// soon as the block (including its signature) is complete.
    Reasoning(Reasoning),
    /// One complete tool call. It is emitted as soon as the arguments are
    /// final, which may be before the model stream ends.
    ToolCall(ToolCall),
    Usage(TokenUsage),
    Done,
}

/// Boxed stream of completion events.
pub type EventStream = BoxStream<'static, crate::Result<StreamEvent>>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_round_trip_through_their_serialized_form() {
        for level in ThinkingLevel::ALL {
            assert_eq!(ThinkingLevel::parse(level.as_str()), Some(level));
        }
        assert_eq!(
            ThinkingLevel::parse("none"),
            None,
            "unknown values must not guess"
        );
        assert_eq!(ThinkingLevel::default(), ThinkingLevel::Off);
    }

    #[test]
    fn levels_are_ordered_weakest_first() {
        assert!(ThinkingLevel::Off < ThinkingLevel::Low);
        assert!(ThinkingLevel::High < ThinkingLevel::Xhigh);
        assert!(ThinkingLevel::Xhigh < ThinkingLevel::Max);
        assert_eq!(ThinkingLevel::ALL.len(), 6);
    }

    #[test]
    fn effort_and_budget_grow_with_the_level() {
        assert_eq!(ThinkingLevel::Off.effort(), None);
        assert_eq!(ThinkingLevel::Max.effort(), Some("max"));
        assert_eq!(ThinkingLevel::Xhigh.effort(), Some("xhigh"));

        let budgets: Vec<Option<u32>> = ThinkingLevel::ALL
            .iter()
            .map(|level| level.budget_tokens())
            .collect();
        assert_eq!(budgets[0], None);
        let ascending = &budgets[1..];
        assert!(
            ascending.windows(2).all(|pair| pair[0] < pair[1]),
            "budgets must increase with the level: {budgets:?}"
        );
    }

    #[test]
    fn weaker_levels_walk_down_to_off() {
        let mut level = ThinkingLevel::Max;
        let mut seen = 0;
        while let Some(weaker) = level.next_weaker() {
            seen += 1;
            level = weaker;
        }
        assert_eq!(level, ThinkingLevel::Off);
        assert_eq!(
            seen, 5,
            "every level above off must have a weaker neighbour"
        );
        assert_eq!(ThinkingLevel::Off.next_weaker(), None);
    }

    #[test]
    fn only_off_disables_thinking() {
        assert!(!ThinkingLevel::Off.is_on());
        for level in ThinkingLevel::ALL
            .iter()
            .filter(|level| **level != ThinkingLevel::Off)
        {
            assert!(level.is_on(), "{level:?}");
        }
    }
}
