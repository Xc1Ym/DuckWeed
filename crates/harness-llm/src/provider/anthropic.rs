//! Anthropic Messages API streaming client.

use crate::provider::common::{
    anthropic_candidates, send_with_retry, sse_events, thinking_rejection, Call, ThinkingRejection,
};
use crate::{
    ApiFormat, ClientConfig, Error, EventStream, Message, Reasoning, Role, StreamEvent,
    ThinkingFallback, ThinkingFallbackKind, ThinkingLevel, TokenUsage, ToolCall,
};
use async_stream::try_stream;
use futures_util::StreamExt;
use serde_json::{json, Value};

/// How a request asks Anthropic for thinking.
///
/// Adaptive thinking (`{"type":"adaptive"}` plus `output_config.effort`) is the
/// current protocol and the only one accepted by Claude 4.7 and later, which
/// reject `budget_tokens` with HTTP 400. Models up to 4.6 predate it and take a
/// fixed budget instead, so the request walks a ladder of modes and stops at the
/// first one the endpoint accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThinkingMode {
    /// Latest protocol. `effort: None` lets the model pick its own depth.
    Adaptive { effort: Option<&'static str> },
    /// Legacy protocol: a fixed thinking-token budget.
    Budget(u32),
    /// No thinking parameter at all.
    Off,
}

/// One rung of the ladder: the wire mode plus the level it represents, so the
/// fallback notice can name the level the request actually ran with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Plan {
    mode: ThinkingMode,
    level: ThinkingLevel,
}

/// Ordered wire modes to try for one requested level, newest protocol first.
///
/// The endpoint's answer is the only reliable capability probe: model names are
/// rewritten by gateways, so nothing here guesses from them. Each rejected rung
/// costs one round-trip, but [`Call::remember_plan`] keeps it to the first
/// request of a session.
fn thinking_plans(level: ThinkingLevel) -> Vec<Plan> {
    if !level.is_on() {
        return vec![Plan {
            mode: ThinkingMode::Off,
            level: ThinkingLevel::Off,
        }];
    }
    let mut plans = Vec::new();
    // Effort at the requested level, then one step weaker: a model that only
    // knows up to `high` still gets asked for the closest supported depth.
    // Two rungs are enough for the realistic case (a model that added `xhigh`
    // later still understands `high`), and deeper probing would only buy one
    // extra rejected request per level.
    let mut step = Some(level);
    for _ in 0..2 {
        let Some(current) = step else { break };
        plans.push(Plan {
            mode: ThinkingMode::Adaptive {
                effort: current.effort(),
            },
            level: current,
        });
        step = current.next_weaker().filter(|next| next.is_on());
    }
    // Adaptive thinking without an effort hint: for models that support adaptive
    // mode but not `output_config.effort`.
    plans.push(Plan {
        mode: ThinkingMode::Adaptive { effort: None },
        level,
    });
    // Pre-4.7 models: a fixed budget is all they understand.
    if let Some(budget) = level.budget_tokens() {
        plans.push(Plan {
            mode: ThinkingMode::Budget(budget),
            level,
        });
    }
    plans.push(Plan {
        mode: ThinkingMode::Off,
        level: ThinkingLevel::Off,
    });
    plans
}

/// First plan after `from` that does not use adaptive thinking, i.e. the rung a
/// model that predates the protocol can actually run.
fn next_legacy_plan(plans: &[Plan], from: usize) -> Option<usize> {
    plans
        .iter()
        .enumerate()
        .skip(from + 1)
        .find(|(_, plan)| !matches!(plan.mode, ThinkingMode::Adaptive { .. }))
        .map(|(index, _)| index)
}

pub(crate) async fn stream(
    call: &Call<'_>,
    cfg: &ClientConfig,
    messages: &[Message],
) -> crate::Result<EventStream> {
    let urls = anthropic_candidates(&cfg.base_url);
    let plans = thinking_plans(cfg.thinking);
    let mut index = call.start_plan().unwrap_or(0).min(plans.len() - 1);
    // Only a rejection seen in this call is worth reporting; a remembered rung
    // was already announced when it was negotiated.
    let mut rejected = false;
    let (response, fallback) = loop {
        let plan = plans[index];
        let body = request_body_with(cfg, messages, plan.mode);
        let attempt = send_with_retry(call, &urls, |url| {
            call.http
                .post(url)
                .header("x-api-key", cfg.api_key.as_str())
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .json(&body)
        })
        .await;
        match attempt {
            Ok(response) => {
                call.remember_plan(index);
                let fallback = rejected.then_some(ThinkingFallback {
                    requested: cfg.thinking,
                    effective: plan.level,
                    kind: if plan.level < cfg.thinking {
                        ThinkingFallbackKind::Level
                    } else {
                        ThinkingFallbackKind::Protocol
                    },
                });
                break (response, fallback);
            }
            // A refused protocol is not going to accept another level of itself,
            // so jump straight to the next mode family instead of probing each
            // remaining level and reporting a downgrade the user never asked for.
            Err(error) if thinking_rejection(&error) == Some(ThinkingRejection::Protocol) => {
                match next_legacy_plan(&plans, index) {
                    Some(next) => {
                        index = next;
                        rejected = true;
                    }
                    None => return Err(error),
                }
            }
            Err(error) if thinking_rejection(&error).is_some() && index + 1 < plans.len() => {
                index += 1;
                rejected = true;
            }
            Err(error) => return Err(error),
        }
    };
    let mut events = sse_events(response, call.policy);

    let stream = try_stream! {
        if let Some(fallback) = fallback {
            yield StreamEvent::ThinkingFallback(fallback);
        }
        let mut finished = false;
        let mut tool: Option<(String, String, String)> = None;
        // Thinking text and its signature arrive as separate deltas; both are
        // needed to replay the block on the next request.
        let mut thinking: Option<(String, Option<String>)> = None;
        let mut redacted: Option<String> = None;
        while let Some(event) = events.next().await {
            let event = event?;
            let data = event.data.trim();
            if data.is_empty() {
                continue;
            }
            let value: Value = serde_json::from_str(data)?;
            let kind = event
                .event
                .as_deref()
                .or_else(|| value.get("type").and_then(Value::as_str))
                .unwrap_or("");

            match kind {
                "message_start" => {
                    if let Some(usage) = value.pointer("/message/usage").and_then(parse_usage) {
                        yield StreamEvent::Usage(usage);
                    }
                }
                "content_block_start" => match value
                    .pointer("/content_block/type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                {
                    "tool_use" => {
                        let id = value
                            .pointer("/content_block/id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        let name = value
                            .pointer("/content_block/name")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        tool = Some((id, name, String::new()));
                    }
                    "thinking" => {
                        let text = value
                            .pointer("/content_block/thinking")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        thinking = Some((text, None));
                    }
                    "redacted_thinking" => {
                        redacted = Some(
                            value
                                .pointer("/content_block/data")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                        );
                    }
                    _ => {}
                },
                "content_block_delta" => {
                    let delta_type = value.pointer("/delta/type").and_then(Value::as_str);
                    if delta_type == Some("text_delta") {
                        if let Some(text) = value.pointer("/delta/text").and_then(Value::as_str) {
                            if !text.is_empty() {
                                yield StreamEvent::TextDelta(text.to_string());
                            }
                        }
                    } else if delta_type == Some("input_json_delta") {
                        if let (Some(entry), Some(partial)) = (
                            tool.as_mut(),
                            value
                                .pointer("/delta/partial_json")
                                .and_then(Value::as_str),
                        ) {
                            entry.2.push_str(partial);
                        }
                    } else if delta_type == Some("thinking_delta") {
                        if let (Some(entry), Some(text)) = (
                            thinking.as_mut(),
                            value
                                .pointer("/delta/thinking")
                                .and_then(Value::as_str),
                        ) {
                            entry.0.push_str(text);
                        }
                    } else if delta_type == Some("signature_delta") {
                        if let (Some(entry), Some(signature)) = (
                            thinking.as_mut(),
                            value
                                .pointer("/delta/signature")
                                .and_then(Value::as_str),
                        ) {
                            entry.1 = Some(signature.to_string());
                        }
                    }
                }
                "content_block_stop" => {
                    if let Some((id, name, arguments)) = tool.take() {
                        if !name.is_empty() {
                            let arguments = if arguments.trim().is_empty() {
                                "{}".to_string()
                            } else {
                                arguments
                            };
                            yield StreamEvent::ToolCall(ToolCall::new(id, name, arguments));
                        }
                    }
                    if let Some(data) = redacted.take() {
                        yield StreamEvent::Reasoning(Reasoning::redacted(
                            ApiFormat::Anthropic,
                            data,
                        ));
                    }
                    if let Some((text, signature)) = thinking.take() {
                        let reasoning = match signature.filter(|value| !value.is_empty()) {
                            Some(signature) => {
                                Reasoning::signed(ApiFormat::Anthropic, text, signature)
                            }
                            // A block without a signature cannot be replayed,
                            // but it is still the reasoning the model produced.
                            None => Reasoning::new(ApiFormat::Anthropic, text),
                        };
                        if !reasoning.text.is_empty() || reasoning.replayable() {
                            yield StreamEvent::Reasoning(reasoning);
                        }
                    }
                }
                "message_delta" => {
                    if let Some(usage) = value.get("usage").and_then(parse_usage) {
                        yield StreamEvent::Usage(usage);
                    }
                }
                "message_stop" => {
                    finished = true;
                    yield StreamEvent::Done;
                    break;
                }
                "error" => {
                    let message = value
                        .pointer("/error/message")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown stream error");
                    Err(Error::Api {
                        status: 200,
                        message: format!("stream error: {message}"),
                    })?;
                }
                _ => {}
            }
        }
        if !finished {
            yield StreamEvent::Done;
        }
    };

    Ok(Box::pin(stream))
}

#[cfg(test)]
fn request_body(cfg: &ClientConfig, messages: &[Message]) -> Value {
    // Newest protocol by default; the ladder below picks a compatible one when
    // the endpoint rejects it.
    let mode = match cfg.thinking {
        ThinkingLevel::Off => ThinkingMode::Off,
        level => ThinkingMode::Adaptive {
            effort: level.effort(),
        },
    };
    request_body_with(cfg, messages, mode)
}

/// Build the request body for one thinking mode.
fn request_body_with(cfg: &ClientConfig, messages: &[Message], mode: ThinkingMode) -> Value {
    let mut serialized: Vec<Value> = Vec::new();
    let thinking_enabled = !matches!(mode, ThinkingMode::Off);
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        match message.role {
            Role::System => {
                index += 1;
            }
            Role::Tool => {
                let mut results: Vec<Value> = Vec::new();
                while index < messages.len() && messages[index].role == Role::Tool {
                    results.push(json!({
                        "type": "tool_result",
                        "tool_use_id": messages[index].tool_call_id.clone().unwrap_or_default(),
                        "content": messages[index].content,
                    }));
                    index += 1;
                }
                serialized.push(json!({ "role": "user", "content": results }));
            }
            Role::Assistant => {
                let mut blocks: Vec<Value> = Vec::new();
                // Replaying thinking blocks is only valid while thinking is
                // enabled; Anthropic rejects them otherwise. The signature is
                // mandatory: a block without one cannot be replayed.
                if thinking_enabled {
                    for block in &message.reasoning {
                        if block.format != ApiFormat::Anthropic || !block.replayable() {
                            continue;
                        }
                        let signature = block.signature.clone().unwrap_or_default();
                        if block.redacted {
                            blocks.push(json!({
                                "type": "redacted_thinking",
                                "data": signature,
                            }));
                        } else {
                            blocks.push(json!({
                                "type": "thinking",
                                "thinking": block.text,
                                "signature": signature,
                            }));
                        }
                    }
                }
                if !message.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": message.content }));
                }
                for call in &message.tool_calls {
                    let input: Value =
                        serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": input,
                    }));
                }
                // Anthropic rejects an empty content array.
                if !blocks.is_empty() {
                    serialized.push(json!({ "role": "assistant", "content": blocks }));
                }
                index += 1;
            }
            _ => {
                serialized.push(json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                }));
                index += 1;
            }
        }
    }
    let max_tokens = cfg.max_tokens.unwrap_or(4096);
    let mut body = json!({
        "model": cfg.model,
        "messages": serialized,
        "stream": true,
        "max_tokens": max_tokens,
    });
    let system = messages
        .iter()
        .find(|message| message.role == Role::System)
        .map(|message| message.content.as_str())
        .or(cfg.system.as_deref());
    if let Some(system) = system {
        body["system"] = Value::String(system.to_string());
    }
    match mode {
        ThinkingMode::Adaptive { effort } => {
            body["thinking"] = json!({ "type": "adaptive" });
            if let Some(effort) = effort {
                body["output_config"] = json!({ "effort": effort });
            }
        }
        ThinkingMode::Budget(budget) => {
            // The API requires budget_tokens < max_tokens.
            body["max_tokens"] = json!(max_tokens.max(budget + 1024));
            body["thinking"] = json!({ "type": "enabled", "budget_tokens": budget });
        }
        ThinkingMode::Off => {}
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
    }
    body
}

fn parse_usage(value: &Value) -> Option<TokenUsage> {
    let input_tokens = value.get("input_tokens").and_then(Value::as_u64);
    let output_tokens = value.get("output_tokens").and_then(Value::as_u64);
    if input_tokens.is_none() && output_tokens.is_none() {
        None
    } else {
        Some(TokenUsage {
            input_tokens,
            output_tokens,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> ClientConfig {
        ClientConfig {
            api_format: crate::ApiFormat::Anthropic,
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk-ant-test".into(),
            model: "claude-test".into(),
            system: Some("be helpful".into()),
            max_tokens: Some(2048),
            thinking: crate::ThinkingLevel::Off,
            tools: Vec::new(),
        }
    }

    #[test]
    fn body_uses_system_and_max_tokens() {
        let body = request_body(
            &config(),
            &[Message::user("hello"), Message::assistant("hi")],
        );
        assert_eq!(body["model"], "claude-test");
        assert_eq!(body["stream"], true);
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["system"], "be helpful");
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[1]["role"], "assistant");
    }

    #[test]
    fn body_serializes_tools_and_tool_blocks() {
        let mut cfg = config();
        cfg.tools = vec![crate::ToolDefinition::new(
            "write",
            "write a file",
            json!({"type": "object"}),
        )];
        let body = request_body(
            &cfg,
            &[
                Message::user("hi"),
                Message::assistant_tool_calls(vec![crate::ToolCall::new(
                    "call_1",
                    "write",
                    "{\"path\":\"a.txt\",\"content\":\"x\"}",
                )]),
                Message::tool_result("call_1", "done"),
            ],
        );
        assert_eq!(body["tools"][0]["name"], "write");
        assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[1]["role"], "assistant");
        assert_eq!(messages[1]["content"][0]["type"], "tool_use");
        assert_eq!(messages[1]["content"][0]["name"], "write");
        assert_eq!(messages[2]["role"], "user");
        assert_eq!(messages[2]["content"][0]["type"], "tool_result");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "call_1");
    }

    #[test]
    fn parses_usage_object() {
        let usage = parse_usage(&json!({ "input_tokens": 11, "output_tokens": 4 }));
        assert_eq!(
            usage,
            Some(TokenUsage {
                input_tokens: Some(11),
                output_tokens: Some(4)
            })
        );
    }

    #[test]
    fn body_replays_signed_thinking_before_text_and_tool_use() {
        let mut cfg = config();
        cfg.max_tokens = Some(4096);
        cfg.thinking = crate::ThinkingLevel::Low;
        let body = request_body(
            &cfg,
            &[Message::assistant_turn(
                "let me look",
                vec![ToolCall::new("call_1", "read", "{\"path\":\"a\"}")],
                vec![Reasoning::signed(
                    ApiFormat::Anthropic,
                    "need the file",
                    "sig-1",
                )],
            )],
        );
        let blocks = body["messages"][0]["content"].as_array().expect("blocks");
        assert_eq!(blocks[0]["type"], "thinking");
        assert_eq!(blocks[0]["thinking"], "need the file");
        assert_eq!(blocks[0]["signature"], "sig-1");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[2]["type"], "tool_use");
    }

    #[test]
    fn body_replays_redacted_thinking() {
        let mut cfg = config();
        cfg.thinking = crate::ThinkingLevel::Low;
        let body = request_body(
            &cfg,
            &[Message::assistant_turn(
                "ok",
                Vec::new(),
                vec![Reasoning::redacted(ApiFormat::Anthropic, "opaque-data")],
            )],
        );
        let blocks = body["messages"][0]["content"].as_array().expect("blocks");
        assert_eq!(blocks[0]["type"], "redacted_thinking");
        assert_eq!(blocks[0]["data"], "opaque-data");
    }

    #[test]
    fn body_uses_adaptive_thinking_with_the_requested_effort() {
        let mut cfg = config();
        cfg.thinking = ThinkingLevel::Max;
        let body = request_body(&cfg, &[Message::user("hi")]);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "max");
        assert!(
            body["thinking"].get("budget_tokens").is_none(),
            "the legacy budget is not part of the adaptive protocol: {body}"
        );
    }

    #[test]
    fn body_uses_a_budget_for_models_without_adaptive_thinking() {
        let mut cfg = config();
        cfg.max_tokens = Some(2048);
        let body = request_body_with(&cfg, &[Message::user("hi")], ThinkingMode::Budget(8192));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["thinking"]["budget_tokens"], 8192);
        assert!(
            body.get("output_config").is_none(),
            "budget mode must not send the adaptive field: {body}"
        );
        assert_eq!(
            body["max_tokens"], 9216,
            "budget_tokens must stay below max_tokens"
        );
    }

    #[test]
    fn controller_plans_start_with_the_newest_protocol() {
        let plans = thinking_plans(ThinkingLevel::High);
        assert_eq!(
            plans[0].mode,
            ThinkingMode::Adaptive {
                effort: Some("high")
            }
        );
        assert_eq!(plans[1].level, ThinkingLevel::Medium, "one step down");
        assert!(
            plans
                .iter()
                .any(|plan| matches!(plan.mode, ThinkingMode::Budget(_))),
            "legacy models need a budget rung"
        );
        assert_eq!(plans.last().expect("last plan").mode, ThinkingMode::Off);
    }

    #[test]
    fn off_uses_a_single_plan() {
        let plans = thinking_plans(ThinkingLevel::Off);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].mode, ThinkingMode::Off);
    }

    #[test]
    fn body_drops_thinking_when_the_request_disables_it() {
        let body = request_body(
            &config(),
            &[Message::assistant_turn(
                "ok",
                Vec::new(),
                vec![Reasoning::signed(ApiFormat::Anthropic, "hidden", "sig")],
            )],
        );
        let blocks = body["messages"][0]["content"].as_array().expect("blocks");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
    }

    #[test]
    fn body_drops_unsigned_thinking() {
        let mut cfg = config();
        cfg.thinking = crate::ThinkingLevel::Low;
        let body = request_body(
            &cfg,
            &[Message::assistant_turn(
                "ok",
                Vec::new(),
                vec![Reasoning::new(ApiFormat::Anthropic, "no signature")],
            )],
        );
        let blocks = body["messages"][0]["content"].as_array().expect("blocks");
        assert_eq!(blocks.len(), 1, "unsigned thinking cannot be replayed");
        assert_eq!(blocks[0]["type"], "text");
    }
}
