//! OpenAI Chat Completions streaming client.

use crate::provider::common::{openai_candidates, send_with_level_fallback, sse_events, Call};
use crate::{
    ApiFormat, ClientConfig, Error, EventStream, Message, Reasoning, Role, StreamEvent, TokenUsage,
    ToolCall,
};
use async_stream::try_stream;
use futures_util::StreamExt;
use serde_json::{json, Value};

pub(crate) async fn stream(
    call: &Call<'_>,
    cfg: &ClientConfig,
    messages: &[Message],
) -> crate::Result<EventStream> {
    let urls = openai_candidates(&cfg.base_url, "chat/completions");
    // Some endpoints only know a subset of `reasoning_effort`, so a rejected
    // level is retried one step weaker instead of failing the run.
    let (response, fallback) = send_with_level_fallback(call, cfg.thinking, &urls, |level, url| {
        let body = request_body(&cfg.with_thinking(level), messages);
        call.http
            .post(url)
            .bearer_auth(&cfg.api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(&body)
    })
    .await?;
    let mut events = sse_events(response, call.policy);

    let stream = try_stream! {
        if let Some(fallback) = fallback {
            yield StreamEvent::ThinkingFallback(fallback);
        }
        let mut finished = false;
        let mut pending: Vec<(String, String, String)> = Vec::new();
        let mut reasoning = String::new();
        let mut reasoning_sent = false;
        let mut last_tool_index: Option<usize> = None;
        while let Some(event) = events.next().await {
            let event = event?;
            let data = event.data.trim();
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                finished = true;
                for call in take_calls(&mut pending, usize::MAX) {
                    yield StreamEvent::ToolCall(call);
                }
                if let Some(block) = take_reasoning(&mut reasoning, &mut reasoning_sent) {
                    yield StreamEvent::Reasoning(block);
                }
                yield StreamEvent::Done;
                break;
            }
            let value: Value = serde_json::from_str(data)?;
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown stream error");
                Err(Error::Api {
                    status: 200,
                    message: format!("stream error: {message}"),
                })?;
            }
            if let Some(usage) = value
                .get("usage")
                .filter(|usage| !usage.is_null())
                .and_then(parse_usage)
            {
                yield StreamEvent::Usage(usage);
            }
            if let Some(text) = pick_reasoning(&value) {
                reasoning.push_str(text);
            }
            if let Some(text) = value
                .pointer("/choices/0/delta/content")
                .and_then(Value::as_str)
            {
                if !text.is_empty() {
                    yield StreamEvent::TextDelta(text.to_string());
                }
            }
            if let Some(calls) = value
                .pointer("/choices/0/delta/tool_calls")
                .and_then(Value::as_array)
            {
                for call in calls {
                    let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    // A new index means the previous call's arguments are final:
                    // flush it now so the executor can overlap the tool with the
                    // rest of the model stream.
                    if last_tool_index.is_some_and(|last| index > last) {
                        for ready in take_calls(&mut pending, index) {
                            yield StreamEvent::ToolCall(ready);
                        }
                    }
                    last_tool_index = Some(index);
                    while pending.len() <= index {
                        pending.push((String::new(), String::new(), String::new()));
                    }
                    if let Some(id) = call.get("id").and_then(Value::as_str) {
                        pending[index].0 = id.to_string();
                    }
                    if let Some(name) = call.pointer("/function/name").and_then(Value::as_str) {
                        pending[index].1 = name.to_string();
                    }
                    if let Some(arguments) = call
                        .pointer("/function/arguments")
                        .and_then(Value::as_str)
                    {
                        pending[index].2.push_str(arguments);
                    }
                }
            }
            // `finish_reason` is the provider's own end-of-message marker. Some
            // gateways omit `[DONE]`, and waiting for it would silently drop the
            // tool calls the model just asked for.
            if value
                .pointer("/choices/0/finish_reason")
                .and_then(Value::as_str)
                .is_some()
            {
                for call in take_calls(&mut pending, usize::MAX) {
                    yield StreamEvent::ToolCall(call);
                }
                if let Some(block) = take_reasoning(&mut reasoning, &mut reasoning_sent) {
                    yield StreamEvent::Reasoning(block);
                }
            }
        }
        if !finished {
            for call in take_calls(&mut pending, usize::MAX) {
                yield StreamEvent::ToolCall(call);
            }
            if let Some(block) = take_reasoning(&mut reasoning, &mut reasoning_sent) {
                yield StreamEvent::Reasoning(block);
            }
            yield StreamEvent::Done;
        }
    };

    Ok(Box::pin(stream))
}

/// Take every completed call with an index below `before`, leaving the vector
/// slots in place so later indices keep addressing the same positions.
fn take_calls(pending: &mut [(String, String, String)], before: usize) -> Vec<ToolCall> {
    let mut calls = Vec::new();
    for (index, entry) in pending.iter_mut().enumerate() {
        if index < before && !entry.1.is_empty() {
            calls.push(ToolCall::new(
                std::mem::take(&mut entry.0),
                std::mem::take(&mut entry.1),
                std::mem::take(&mut entry.2),
            ));
        }
    }
    calls
}

/// One reasoning block per response: Chat Completions streams `reasoning_content`
/// as plain deltas and never gives an explicit terminator, so it is emitted when
/// the message ends.
fn take_reasoning(text: &mut String, sent: &mut bool) -> Option<Reasoning> {
    if *sent || text.trim().is_empty() {
        return None;
    }
    *sent = true;
    Some(Reasoning::new(ApiFormat::OpenAiChat, std::mem::take(text)))
}

/// Reasoning models disagree on the field name: DeepSeek uses
/// `reasoning_content`, OpenRouter/vLLM emit `reasoning` or `reasoning_text`.
/// Read one of them per delta so a provider that sends two is not counted twice.
fn pick_reasoning(value: &Value) -> Option<&str> {
    let delta = value.pointer("/choices/0/delta")?;
    ["reasoning_content", "reasoning", "reasoning_text"]
        .iter()
        .find_map(|name| delta.get(*name).and_then(Value::as_str))
        .filter(|text| !text.is_empty())
}

fn request_body(cfg: &ClientConfig, messages: &[Message]) -> Value {
    let mut serialized = Vec::with_capacity(messages.len() + 1);
    let has_system_message = messages.iter().any(|message| message.role == Role::System);
    if !has_system_message {
        if let Some(system) = &cfg.system {
            serialized.push(json!({ "role": "system", "content": system }));
        }
    }
    for message in messages {
        match message.role {
            Role::Tool => {
                serialized.push(json!({
                    "role": "tool",
                    "tool_call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": message.content,
                }));
            }
            Role::Assistant => {
                let mut value = json!({
                    "role": "assistant",
                    "content": if message.content.is_empty() && !message.tool_calls.is_empty() {
                        Value::Null
                    } else {
                        json!(message.content)
                    },
                });
                if !message.tool_calls.is_empty() {
                    let calls: Vec<Value> = message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id,
                                "type": "function",
                                "function": {
                                    "name": call.name,
                                    "arguments": call.arguments,
                                },
                            })
                        })
                        .collect();
                    value["tool_calls"] = Value::Array(calls);
                }
                // DeepSeek-style thinking requires the previous turn's
                // reasoning to be replayed verbatim once tools are in play;
                // other reasoning models either use it or ignore it.
                let reasoning: String = message
                    .reasoning
                    .iter()
                    .filter(|block| block.format == ApiFormat::OpenAiChat && !block.redacted)
                    .map(|block| block.text.as_str())
                    .collect();
                if !reasoning.is_empty() {
                    value["reasoning_content"] = Value::String(reasoning);
                } else if cfg.thinking.is_on() && !cfg.tools.is_empty() {
                    // DeepSeek rejects a tools request whose assistant turns
                    // lack the field, even when a turn was written by the app
                    // (plan mode) or saved before reasoning was recorded.
                    value["reasoning_content"] = Value::String(String::new());
                }
                serialized.push(value);
            }
            _ => {
                serialized.push(json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                }));
            }
        }
    }
    let mut body = json!({
        "model": cfg.model,
        "messages": serialized,
        "stream": true,
    });
    if let Some(effort) = cfg.thinking.effort() {
        body["reasoning_effort"] = json!(effort);
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    },
                })
            })
            .collect();
        body["tools"] = Value::Array(tools);
        body["tool_choice"] = json!("auto");
    }
    body
}

fn parse_usage(value: &Value) -> Option<TokenUsage> {
    let input_tokens = value.get("prompt_tokens").and_then(Value::as_u64);
    let output_tokens = value.get("completion_tokens").and_then(Value::as_u64);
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
    use crate::ThinkingLevel;

    fn config() -> ClientConfig {
        ClientConfig {
            api_format: crate::ApiFormat::OpenAiChat,
            base_url: "https://api.openai.com/v1".into(),
            api_key: "sk-test".into(),
            model: "gpt-test".into(),
            system: Some("be helpful".into()),
            max_tokens: None,
            thinking: crate::ThinkingLevel::Off,
            tools: Vec::new(),
        }
    }

    #[test]
    fn body_contains_system_and_history() {
        let body = request_body(
            &config(),
            &[
                Message::user("hello"),
                Message::assistant("hi"),
                Message::user("again"),
            ],
        );
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["stream"], true);
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        assert_eq!(messages[1]["content"], "hello");
        assert_eq!(messages[2]["role"], "assistant");
    }

    #[test]
    fn body_does_not_duplicate_existing_system_message() {
        let body = request_body(
            &config(),
            &[Message::system("custom"), Message::user("hello")],
        );
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["content"], "custom");
    }

    #[test]
    fn body_serializes_tools_and_tool_messages() {
        let mut cfg = config();
        cfg.tools = vec![crate::ToolDefinition::new(
            "bash",
            "run a command",
            json!({"type": "object", "properties": {}}),
        )];
        let body = request_body(
            &cfg,
            &[
                Message::user("hi"),
                Message::assistant_tool_calls(vec![crate::ToolCall::new(
                    "call_1",
                    "bash",
                    "{\"command\":\"ls\"}",
                )]),
                Message::tool_result("call_1", "out"),
            ],
        );
        assert_eq!(body["tools"][0]["function"]["name"], "bash");
        assert_eq!(body["tool_choice"], "auto");
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
        assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "bash");
        assert_eq!(messages[3]["role"], "tool");
        assert_eq!(messages[3]["tool_call_id"], "call_1");
    }

    #[test]
    fn parses_usage() {
        let usage = parse_usage(&json!({ "prompt_tokens": 3, "completion_tokens": 5 }));
        assert_eq!(
            usage,
            Some(TokenUsage {
                input_tokens: Some(3),
                output_tokens: Some(5)
            })
        );
        assert_eq!(parse_usage(&json!({})), None);
    }

    #[test]
    fn body_replays_reasoning_content_on_assistant_turns() {
        let body = request_body(
            &config(),
            &[
                Message::user("hi"),
                Message::assistant_turn(
                    "done",
                    Vec::new(),
                    vec![Reasoning::new(ApiFormat::OpenAiChat, "step one")],
                ),
            ],
        );
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages[2]["reasoning_content"], "step one");
        assert_eq!(messages[2]["content"], "done");
    }

    #[test]
    fn body_replays_reasoning_next_to_tool_calls() {
        let body = request_body(
            &config(),
            &[Message::assistant_turn(
                String::new(),
                vec![ToolCall::new("call_1", "read", "{}")],
                vec![Reasoning::new(ApiFormat::OpenAiChat, "need a file")],
            )],
        );
        let message = &body["messages"][1];
        assert_eq!(message["reasoning_content"], "need a file");
        assert_eq!(message["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn body_keeps_the_reasoning_field_present_in_thinking_tool_mode() {
        let mut cfg = config();
        cfg.thinking = ThinkingLevel::High;
        cfg.tools = vec![crate::ToolDefinition::new(
            "read",
            "read a file",
            json!({"type": "object"}),
        )];
        let body = request_body(
            &cfg,
            &[Message::assistant_tool_calls(vec![ToolCall::new(
                "call_1", "read", "{}",
            )])],
        );
        let message = &body["messages"][1];
        assert_eq!(
            message["reasoning_content"], "",
            "a tools request in thinking mode must carry the field"
        );
    }

    #[test]
    fn body_ignores_reasoning_from_another_wire_format() {
        let body = request_body(
            &config(),
            &[Message::assistant_turn(
                "done",
                Vec::new(),
                vec![Reasoning::signed(ApiFormat::Anthropic, "hidden", "sig")],
            )],
        );
        assert!(
            body["messages"][1].get("reasoning_content").is_none(),
            "an Anthropic signature must not be sent to a Chat endpoint"
        );
    }

    #[test]
    fn pick_reasoning_supports_provider_aliases() {
        assert_eq!(
            pick_reasoning(&json!({"choices": [{"delta": {"reasoning_content": "a"}}]})),
            Some("a")
        );
        assert_eq!(
            pick_reasoning(&json!({"choices": [{"delta": {"reasoning": "b"}}]})),
            Some("b")
        );
        assert_eq!(
            pick_reasoning(&json!({"choices": [{"delta": {"reasoning_text": "c"}}]})),
            Some("c")
        );
        assert_eq!(
            pick_reasoning(
                &json!({"choices": [{"delta": {"reasoning_content": "a", "reasoning": "b"}}]})
            ),
            Some("a"),
            "a provider that emits two aliases must not double the text"
        );
        assert_eq!(pick_reasoning(&json!({"choices": [{"delta": {}}]})), None);
    }

    #[test]
    fn body_carries_the_requested_level_verbatim() {
        for (level, expected) in [
            (ThinkingLevel::Low, "low"),
            (ThinkingLevel::Xhigh, "xhigh"),
            (ThinkingLevel::Max, "max"),
        ] {
            let mut cfg = config();
            cfg.thinking = level;
            let body = request_body(&cfg, &[Message::user("hi")]);
            assert_eq!(body["reasoning_effort"], expected, "{level:?}");
        }
    }

    #[test]
    fn body_omits_reasoning_effort_when_thinking_is_off() {
        let body = request_body(&config(), &[Message::user("hi")]);
        assert!(body.get("reasoning_effort").is_none(), "{body}");
    }

    #[test]
    fn take_calls_flushes_completed_indices_in_order() {
        let mut pending = vec![
            ("call_1".to_string(), "read".to_string(), "{}".to_string()),
            ("call_2".to_string(), "bash".to_string(), "{}".to_string()),
        ];
        let first = take_calls(&mut pending, 1);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, "call_1");
        assert!(
            pending[0].1.is_empty(),
            "a flushed slot must not be emitted twice"
        );

        let rest = take_calls(&mut pending, usize::MAX);
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].id, "call_2");
        assert!(take_calls(&mut pending, usize::MAX).is_empty());
    }
}
