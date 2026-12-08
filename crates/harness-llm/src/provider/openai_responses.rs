//! OpenAI Responses API streaming client.

use crate::provider::common::{openai_candidates, send_with_level_fallback, sse_events, Call};
use crate::{
    ApiFormat, ClientConfig, Error, EventStream, Message, Reasoning, Role, StreamEvent,
    ThinkingLevel, TokenUsage, ToolCall,
};
use async_stream::try_stream;
use futures_util::StreamExt;
use serde_json::{json, Value};

/// One function call assembled from Responses streaming events.
#[derive(Debug, Default)]
struct PendingCall {
    /// Responses item id (`fc_...`); argument deltas are addressed by it.
    item_id: String,
    /// Tool-call id (`call_...`) used when reporting the result back.
    call_id: String,
    name: String,
    arguments: String,
    /// Set once the call has been emitted, so `response.completed` repeating it
    /// does not run the same tool twice.
    emitted: bool,
    /// Set when `output_item.done` confirmed the arguments are final.
    done: bool,
}

impl PendingCall {
    fn tool_call(&self) -> Option<ToolCall> {
        if self.name.is_empty() {
            return None;
        }
        Some(ToolCall::new(
            self.call_id.clone(),
            self.name.clone(),
            self.arguments.clone(),
        ))
    }
}

/// Collects function calls that are spread over several stream events.
///
/// A call is announced by `response.output_item.added`/`done` (carrying
/// `item.id`, e.g. `fc_...`) and repeated inside `response.completed`, which
/// carries both `id` and `call_id` (`call_...`). Both views describe one call,
/// so they are merged into a single ordered list; keying them separately used
/// to emit every tool call twice.
#[derive(Debug, Default)]
struct CallAccumulator {
    calls: Vec<PendingCall>,
}

impl CallAccumulator {
    /// Merge one item snapshot, matching an existing call on either id.
    fn upsert(&mut self, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
        let arguments = item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if let Some(call) = self.calls.iter_mut().find(|call| {
            (!item_id.is_empty() && call.item_id == item_id)
                || (!call_id.is_empty() && call.call_id == call_id)
        }) {
            if !item_id.is_empty() {
                call.item_id = item_id.to_string();
            }
            if !call_id.is_empty() {
                call.call_id = call_id.to_string();
            }
            if !name.is_empty() {
                call.name = name.to_string();
            }
            // `added` ships empty arguments and `completed` repeats the final
            // JSON, so only non-empty snapshots replace the text accumulated
            // from argument deltas.
            if !arguments.is_empty() {
                call.arguments = arguments.to_string();
            }
        } else {
            self.calls.push(PendingCall {
                item_id: item_id.to_string(),
                call_id: call_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
                emitted: false,
                done: false,
            });
        }
    }

    /// Merge a finished item and emit the call the first time it is complete.
    fn finish(&mut self, item: &Value) -> Option<ToolCall> {
        self.upsert(item);
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let item_call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let call = self.calls.iter_mut().find(|call| {
            (!item_id.is_empty() && call.item_id == item_id)
                || (!item_call_id.is_empty() && call.call_id == item_call_id)
        })?;
        call.done = true;
        if call.emitted {
            return None;
        }
        call.emitted = true;
        call.tool_call()
    }

    /// Append an argument fragment addressed by the item id.
    fn push_delta(&mut self, item_id: &str, delta: &str) {
        if let Some(call) = self.calls.iter_mut().find(|call| call.item_id == item_id) {
            call.arguments.push_str(delta);
        }
    }

    /// Take every call not emitted yet, in output order. `completed` means the
    /// provider confirmed the response, so a call without `output_item.done`
    /// still has final arguments.
    fn take_remaining(&mut self, completed: bool) -> Vec<ToolCall> {
        self.calls
            .iter_mut()
            .filter_map(|call| {
                if call.emitted || (!completed && !call.done) {
                    return None;
                }
                call.emitted = true;
                call.tool_call()
            })
            .collect()
    }
}

/// Reasoning items are addressed by item id and may arrive as deltas, as an
/// item snapshot, or only inside `response.completed`.
#[derive(Debug, Default)]
struct ReasoningAccumulator {
    items: Vec<PendingReasoning>,
}

#[derive(Debug, Default)]
struct PendingReasoning {
    item_id: String,
    text: String,
    encrypted: String,
    emitted: bool,
}

impl ReasoningAccumulator {
    fn upsert(&mut self, item: &Value) {
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let text = reasoning_text(item);
        let encrypted = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !item_id.is_empty() {
            if let Some(entry) = self.items.iter_mut().find(|entry| entry.item_id == item_id) {
                merge_reasoning(entry, &text, encrypted);
                return;
            }
        } else if let Some(entry) = self
            .items
            .last_mut()
            .filter(|entry| entry.item_id.is_empty())
        {
            // A gateway that omits item ids still sends one reasoning item per
            // response; merging keeps the repeated snapshot from duplicating.
            merge_reasoning(entry, &text, encrypted);
            return;
        }
        self.items.push(PendingReasoning {
            item_id: item_id.to_string(),
            text,
            encrypted: encrypted.to_string(),
            emitted: false,
        });
    }

    fn push_delta(&mut self, item_id: &str, delta: &str) {
        if let Some(entry) = self.items.iter_mut().find(|entry| entry.item_id == item_id) {
            entry.text.push_str(delta);
        } else {
            self.items.push(PendingReasoning {
                item_id: item_id.to_string(),
                text: delta.to_string(),
                ..PendingReasoning::default()
            });
        }
    }

    fn finish(&mut self, item: &Value) -> Option<Reasoning> {
        self.upsert(item);
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or_default();
        let entry = self.items.iter_mut().find(|entry| {
            (!item_id.is_empty() && entry.item_id == item_id)
                || (item_id.is_empty() && !entry.emitted)
        })?;
        take_reasoning(entry)
    }

    fn take_remaining(&mut self) -> Vec<Reasoning> {
        self.items.iter_mut().filter_map(take_reasoning).collect()
    }
}

fn merge_reasoning(entry: &mut PendingReasoning, text: &str, encrypted: &str) {
    if !text.is_empty() {
        entry.text = text.to_string();
    }
    if !encrypted.is_empty() {
        entry.encrypted = encrypted.to_string();
    }
}

fn take_reasoning(entry: &mut PendingReasoning) -> Option<Reasoning> {
    if entry.emitted || (entry.text.is_empty() && entry.encrypted.is_empty()) {
        return None;
    }
    entry.emitted = true;
    let mut reasoning = if entry.encrypted.is_empty() {
        Reasoning::new(ApiFormat::OpenAiResponses, entry.text.clone())
    } else {
        Reasoning::signed(
            ApiFormat::OpenAiResponses,
            entry.text.clone(),
            entry.encrypted.clone(),
        )
    };
    if !entry.item_id.is_empty() {
        reasoning.id = Some(entry.item_id.clone());
    }
    Some(reasoning)
}

/// Reasoning text from an item: `summary` (summary_text parts) and/or
/// `content` (reasoning_text parts). Models fill one or the other.
fn reasoning_text(item: &Value) -> String {
    for key in ["summary", "content"] {
        if let Some(parts) = item.get(key).and_then(Value::as_array) {
            let mut text = String::new();
            for part in parts {
                if let Some(fragment) = part.get("text").and_then(Value::as_str) {
                    text.push_str(fragment);
                }
            }
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

pub(crate) async fn stream(
    call: &Call<'_>,
    cfg: &ClientConfig,
    messages: &[Message],
) -> crate::Result<EventStream> {
    let urls = openai_candidates(&cfg.base_url, "responses");
    // `reasoning.effort` is only understood by some models; a rejected value is
    // retried one step weaker instead of failing the run.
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
        let mut calls = CallAccumulator::default();
        let mut reasoning = ReasoningAccumulator::default();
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
                "response.output_text.delta" => {
                    if let Some(delta) = value.get("delta").and_then(Value::as_str) {
                        if !delta.is_empty() {
                            yield StreamEvent::TextDelta(delta.to_string());
                        }
                    }
                }
                "response.reasoning_summary_text.delta"
                | "response.reasoning_text.delta" => {
                    if let (Some(item_id), Some(delta)) = (
                        value.get("item_id").and_then(Value::as_str),
                        value.get("delta").and_then(Value::as_str),
                    ) {
                        if !delta.is_empty() {
                            reasoning.push_delta(item_id, delta);
                        }
                    }
                }
                "response.output_item.added" => {
                    if let Some(item) = value.get("item") {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => calls.upsert(item),
                            Some("reasoning") => reasoning.upsert(item),
                            _ => {}
                        }
                    }
                }
                "response.output_item.done" => {
                    if let Some(item) = value.get("item") {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                if let Some(call) = calls.finish(item) {
                                    yield StreamEvent::ToolCall(call);
                                }
                            }
                            Some("reasoning") => {
                                if let Some(block) = reasoning.finish(item) {
                                    yield StreamEvent::Reasoning(block);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "response.function_call_arguments.delta" => {
                    if let (Some(item_id), Some(delta)) = (
                        value.get("item_id").and_then(Value::as_str),
                        value.get("delta").and_then(Value::as_str),
                    ) {
                        if !delta.is_empty() {
                            calls.push_delta(item_id, delta);
                        }
                    }
                }
                "response.completed" => {
                    if let Some(output) = value.pointer("/response/output").and_then(Value::as_array)
                    {
                        for item in output {
                            match item.get("type").and_then(Value::as_str) {
                                Some("function_call") => calls.upsert(item),
                                Some("reasoning") => reasoning.upsert(item),
                                _ => {}
                            }
                        }
                    }
                    for block in reasoning.take_remaining() {
                        yield StreamEvent::Reasoning(block);
                    }
                    for call in calls.take_remaining(true) {
                        yield StreamEvent::ToolCall(call);
                    }
                    if let Some(usage) = value.pointer("/response/usage").and_then(parse_usage) {
                        yield StreamEvent::Usage(usage);
                    }
                    finished = true;
                    yield StreamEvent::Done;
                    break;
                }
                "response.failed" | "response.incomplete" | "error" | "response.error" => {
                    let message = value
                        .pointer("/response/error/message")
                        .or_else(|| value.pointer("/error/message"))
                        .or_else(|| value.get("message"))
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
            for block in reasoning.take_remaining() {
                yield StreamEvent::Reasoning(block);
            }
            // Only calls whose arguments were confirmed final; a truncated
            // stream must not execute a half-parsed command.
            for call in calls.take_remaining(false) {
                yield StreamEvent::ToolCall(call);
            }
            yield StreamEvent::Done;
        }
    };

    Ok(Box::pin(stream))
}

fn request_body(cfg: &ClientConfig, messages: &[Message]) -> Value {
    let mut input: Vec<Value> = Vec::new();
    let reasoning_enabled = cfg.thinking != ThinkingLevel::Off;
    for message in messages {
        match message.role {
            Role::System => {}
            Role::Tool => {
                input.push(json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "output": message.content,
                }));
            }
            Role::Assistant => {
                // Reasoning items precede the assistant turn they belong to,
                // exactly as the provider returned them.
                if reasoning_enabled {
                    for block in &message.reasoning {
                        if block.format != ApiFormat::OpenAiResponses || !block.replayable() {
                            continue;
                        }
                        let mut item = json!({
                            "type": "reasoning",
                            "encrypted_content": block.signature.clone().unwrap_or_default(),
                        });
                        if let Some(id) = block.id.as_deref().filter(|id| !id.is_empty()) {
                            item["id"] = Value::String(id.to_string());
                        }
                        if !block.text.is_empty() {
                            item["summary"] = json!([{
                                "type": "summary_text",
                                "text": block.text,
                            }]);
                        }
                        input.push(item);
                    }
                }
                if !message.content.is_empty() {
                    input.push(json!({
                        "role": "assistant",
                        "content": message.content,
                    }));
                }
                for call in &message.tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.name,
                        "arguments": call.arguments,
                    }));
                }
            }
            _ => {
                input.push(json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                }));
            }
        }
    }
    let mut body = json!({
        "model": cfg.model,
        "input": input,
        "stream": true,
    });
    if reasoning_enabled {
        // Stateless mode: full history is sent on every call anyway, and the
        // provider then returns reasoning items with `encrypted_content`, which
        // the next request needs to replay them.
        body["store"] = json!(false);
    }
    let system = messages
        .iter()
        .find(|message| message.role == Role::System)
        .map(|message| message.content.as_str())
        .or(cfg.system.as_deref());
    if let Some(system) = system {
        body["instructions"] = Value::String(system.to_string());
    }
    if let Some(effort) = cfg.thinking.effort() {
        body["reasoning"] = json!({ "effort": effort });
    }
    if !cfg.tools.is_empty() {
        let tools: Vec<Value> = cfg
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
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
            api_format: crate::ApiFormat::OpenAiResponses,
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
    fn body_uses_input_and_instructions() {
        let body = request_body(
            &config(),
            &[Message::user("hello"), Message::assistant("hi")],
        );
        assert_eq!(body["model"], "gpt-test");
        assert_eq!(body["stream"], true);
        assert_eq!(body["instructions"], "be helpful");
        let input = body["input"].as_array().expect("input");
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"], "hello");
        assert_eq!(input[1]["role"], "assistant");
    }

    #[test]
    fn body_serializes_tools_and_function_items() {
        let mut cfg = config();
        cfg.tools = vec![crate::ToolDefinition::new(
            "read",
            "read a file",
            json!({"type": "object"}),
        )];
        let body = request_body(
            &cfg,
            &[
                Message::user("hi"),
                Message::assistant_tool_calls(vec![crate::ToolCall::new(
                    "call_1",
                    "read",
                    "{\"path\":\"a.txt\"}",
                )]),
                Message::tool_result("call_1", "content"),
            ],
        );
        assert_eq!(body["tools"][0]["name"], "read");
        assert_eq!(body["tools"][0]["type"], "function");
        let input = body["input"].as_array().expect("input");
        assert_eq!(input[1]["type"], "function_call");
        assert_eq!(input[1]["name"], "read");
        assert_eq!(input[2]["type"], "function_call_output");
        assert_eq!(input[2]["call_id"], "call_1");
    }

    #[test]
    fn body_carries_the_requested_effort_verbatim() {
        for (level, expected) in [
            (crate::ThinkingLevel::Low, "low"),
            (crate::ThinkingLevel::Xhigh, "xhigh"),
            (crate::ThinkingLevel::Max, "max"),
        ] {
            let mut cfg = config();
            cfg.thinking = level;
            let body = request_body(&cfg, &[Message::user("hi")]);
            assert_eq!(body["reasoning"]["effort"], expected, "{level:?}");
        }
    }

    #[test]
    fn body_disables_server_side_storage_in_reasoning_mode() {
        let mut cfg = config();
        cfg.thinking = crate::ThinkingLevel::High;
        let body = request_body(&cfg, &[Message::user("hi")]);
        assert_eq!(body["store"], false);

        let body = request_body(&config(), &[Message::user("hi")]);
        assert!(
            body.get("store").is_none(),
            "plain chat keeps the provider default"
        );
    }

    #[test]
    fn body_replays_encrypted_reasoning_before_the_assistant_turn() {
        let mut cfg = config();
        cfg.thinking = crate::ThinkingLevel::High;
        let mut reasoning = Reasoning::signed(ApiFormat::OpenAiResponses, "summary", "enc");
        reasoning.id = Some("rs_1".into());
        let body = request_body(
            &cfg,
            &[Message::assistant_turn(
                "answer",
                vec![ToolCall::new("call_1", "read", "{}")],
                vec![reasoning],
            )],
        );
        let input = body["input"].as_array().expect("input");
        assert_eq!(input[0]["type"], "reasoning");
        assert_eq!(input[0]["id"], "rs_1");
        assert_eq!(input[0]["encrypted_content"], "enc");
        assert_eq!(input[0]["summary"][0]["text"], "summary");
        assert_eq!(input[1]["role"], "assistant");
        assert_eq!(input[2]["type"], "function_call");
    }

    #[test]
    fn body_skips_reasoning_when_thinking_is_off() {
        let mut reasoning = Reasoning::signed(ApiFormat::OpenAiResponses, "summary", "enc");
        reasoning.id = Some("rs_1".into());
        let body = request_body(
            &config(),
            &[Message::assistant_turn(
                "answer",
                Vec::new(),
                vec![reasoning],
            )],
        );
        let input = body["input"].as_array().expect("input");
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "assistant");
    }

    #[test]
    fn body_does_not_replay_reasoning_without_encrypted_content() {
        let mut cfg = config();
        cfg.thinking = crate::ThinkingLevel::High;
        let body = request_body(
            &cfg,
            &[Message::assistant_turn(
                "answer",
                Vec::new(),
                vec![Reasoning::new(ApiFormat::OpenAiResponses, "summary only")],
            )],
        );
        let input = body["input"].as_array().expect("input");
        assert_eq!(input.len(), 1, "an unsigned item cannot be replayed");
    }

    #[test]
    fn parses_usage_object() {
        let usage = parse_usage(&json!({ "input_tokens": 7, "output_tokens": 9 }));
        assert_eq!(
            usage,
            Some(TokenUsage {
                input_tokens: Some(7),
                output_tokens: Some(9)
            })
        );
    }

    fn function_call_item(id: &str, call_id: &str, name: &str, arguments: &str) -> Value {
        json!({
            "id": id,
            "type": "function_call",
            "call_id": call_id,
            "name": name,
            "arguments": arguments,
        })
    }

    #[test]
    fn accumulator_merges_item_and_call_identifiers() {
        let mut calls = CallAccumulator::default();
        // Streamed view: added -> argument deltas -> done.
        calls.upsert(&function_call_item("fc_1", "call_1", "read", ""));
        calls.push_delta("fc_1", "{\"path\":");
        calls.push_delta("fc_1", "\"a.txt\"}");
        calls.upsert(&function_call_item(
            "fc_1",
            "call_1",
            "read",
            "{\"path\":\"a.txt\"}",
        ));
        // `response.completed` repeats the same call with both identifiers.
        calls.upsert(&function_call_item(
            "fc_1",
            "call_1",
            "read",
            "{\"path\":\"a.txt\"}",
        ));

        let calls = calls.take_remaining(true);
        assert_eq!(calls.len(), 1, "one call must not be aggregated twice");
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[0].name, "read");
        assert_eq!(calls[0].arguments, "{\"path\":\"a.txt\"}");
    }

    #[test]
    fn accumulator_keeps_output_order_and_matches_by_call_id() {
        let mut calls = CallAccumulator::default();
        calls.upsert(&function_call_item("fc_1", "call_1", "read", "{}"));
        calls.upsert(&function_call_item("fc_2", "call_2", "bash", "{}"));
        // Compatible gateways may omit item.id in one of the views; the
        // call id still has to merge into the same pending call.
        calls.upsert(&function_call_item(
            "",
            "call_2",
            "bash",
            "{\"command\":\"ls\"}",
        ));

        let calls = calls.take_remaining(true);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].id, "call_1");
        assert_eq!(calls[1].id, "call_2");
        assert_eq!(calls[1].arguments, "{\"command\":\"ls\"}");
    }

    #[test]
    fn a_finished_call_is_emitted_once_and_immediately() {
        let mut calls = CallAccumulator::default();
        calls.upsert(&function_call_item("fc_1", "call_1", "read", ""));
        calls.push_delta("fc_1", "{\"path\":\"a.txt\"}");
        let emitted = calls
            .finish(&function_call_item(
                "fc_1",
                "call_1",
                "read",
                "{\"path\":\"a.txt\"}",
            ))
            .expect("finished call");
        assert_eq!(emitted.id, "call_1");
        assert!(calls
            .finish(&function_call_item(
                "fc_1",
                "call_1",
                "read",
                "{\"path\":\"a.txt\"}"
            ))
            .is_none());
        assert!(calls.take_remaining(true).is_empty());
    }

    #[test]
    fn a_truncated_call_is_not_executed() {
        let mut calls = CallAccumulator::default();
        calls.upsert(&function_call_item("fc_1", "call_1", "bash", ""));
        calls.push_delta("fc_1", "{\"command\":");
        assert!(
            calls.take_remaining(false).is_empty(),
            "half-parsed arguments must never run"
        );
    }

    #[test]
    fn reasoning_accumulator_keeps_text_and_encrypted_payload() {
        let mut reasoning = ReasoningAccumulator::default();
        reasoning.push_delta("rs_1", "step ");
        reasoning.push_delta("rs_1", "two");
        let block = reasoning
            .finish(&json!({
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "step two"}],
                "encrypted_content": "enc",
            }))
            .expect("reasoning block");
        assert_eq!(block.text, "step two");
        assert_eq!(block.signature.as_deref(), Some("enc"));
        assert_eq!(block.id.as_deref(), Some("rs_1"));
        assert_eq!(block.format, ApiFormat::OpenAiResponses);
    }
}
