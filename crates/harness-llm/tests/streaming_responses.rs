//! Integration test: OpenAI Responses streaming must emit each function call once.
//!
//! A function call is announced by `response.output_item.added`/`done` (keyed by
//! the item id `fc_...`) and repeated in `response.completed`, which carries the
//! same item plus its tool-call id `call_...`. Both views describe one call, so
//! the parser must not emit it twice: the agent loop executes every emitted call
//! and would run the same tool twice.

use std::io::{Read, Write};
use std::net::TcpListener;

use futures_util::StreamExt;
use harness_llm::{
    ApiFormat, ClientConfig, LlmClient, Message, RequestPolicy, StreamEvent, ThinkingLevel,
};
use serde_json::{json, Value};

fn push_sse(body: &mut String, event: &str, data: Value) {
    body.push_str("event: ");
    body.push_str(event);
    body.push_str("\ndata: ");
    body.push_str(&data.to_string());
    body.push_str("\n\n");
}

/// Two function calls, streamed the way OpenAI's Responses API emits them.
fn two_tool_calls_body() -> String {
    let mut body = String::new();
    push_sse(
        &mut body,
        "response.created",
        json!({"type": "response.created", "response": {"id": "resp_1"}}),
    );
    push_sse(
        &mut body,
        "response.output_item.added",
        json!({
            "type": "response.output_item.added",
            "output_index": 0,
            "item": {
                "id": "fc_alpha",
                "type": "function_call",
                "status": "in_progress",
                "call_id": "call_alpha",
                "name": "read",
                "arguments": "",
            },
        }),
    );
    push_sse(
        &mut body,
        "response.function_call_arguments.delta",
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_alpha",
            "output_index": 0,
            "delta": "{\"path\":",
        }),
    );
    push_sse(
        &mut body,
        "response.function_call_arguments.delta",
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_alpha",
            "output_index": 0,
            "delta": "\"a.txt\"}",
        }),
    );
    push_sse(
        &mut body,
        "response.function_call_arguments.done",
        json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_alpha",
            "output_index": 0,
            "arguments": "{\"path\":\"a.txt\"}",
        }),
    );
    push_sse(
        &mut body,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "output_index": 0,
            "item": {
                "id": "fc_alpha",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_alpha",
                "name": "read",
                "arguments": "{\"path\":\"a.txt\"}",
            },
        }),
    );
    push_sse(
        &mut body,
        "response.output_item.added",
        json!({
            "type": "response.output_item.added",
            "output_index": 1,
            "item": {
                "id": "fc_beta",
                "type": "function_call",
                "status": "in_progress",
                "call_id": "call_beta",
                "name": "bash",
                "arguments": "",
            },
        }),
    );
    push_sse(
        &mut body,
        "response.function_call_arguments.delta",
        json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_beta",
            "output_index": 1,
            "delta": "{\"command\":\"ls\"}",
        }),
    );
    push_sse(
        &mut body,
        "response.output_item.done",
        json!({
            "type": "response.output_item.done",
            "output_index": 1,
            "item": {
                "id": "fc_beta",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_beta",
                "name": "bash",
                "arguments": "{\"command\":\"ls\"}",
            },
        }),
    );
    push_sse(
        &mut body,
        "response.completed",
        json!({
            "type": "response.completed",
            "response": {
                "id": "resp_1",
                "output": [
                    {
                        "id": "fc_alpha",
                        "type": "function_call",
                        "status": "completed",
                        "call_id": "call_alpha",
                        "name": "read",
                        "arguments": "{\"path\":\"a.txt\"}",
                    },
                    {
                        "id": "fc_beta",
                        "type": "function_call",
                        "status": "completed",
                        "call_id": "call_beta",
                        "name": "bash",
                        "arguments": "{\"command\":\"ls\"}",
                    },
                ],
                "usage": {"input_tokens": 10, "output_tokens": 20},
            },
        }),
    );
    body
}

/// Serve one canned SSE response on a throw-away loopback port.
fn serve_once(body: String) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 4096];
        let _ = stream.read(&mut buffer);
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).expect("write");
    });
    port
}

#[tokio::test]
async fn responses_stream_emits_each_function_call_once() {
    let port = serve_once(two_tool_calls_body());
    let client = LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiResponses,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "test-key".into(),
            model: "gpt-test".into(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client");

    let mut stream = client
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");
    let mut calls = Vec::new();
    let mut usage = None;
    let mut done = false;
    while let Some(event) = stream.next().await {
        match event.expect("stream event") {
            StreamEvent::ToolCall(call) => calls.push(call),
            StreamEvent::Usage(value) => usage = Some(value),
            StreamEvent::Done => done = true,
            StreamEvent::TextDelta(_) => {}
            StreamEvent::Reasoning(_) => {}
            StreamEvent::ThinkingFallback(_) => {}
        }
    }

    assert!(done, "stream must finish with Done");
    assert_eq!(
        calls.len(),
        2,
        "each function call must be emitted exactly once, got {calls:?}"
    );
    assert_eq!(calls[0].id, "call_alpha");
    assert_eq!(calls[0].name, "read");
    assert_eq!(calls[0].arguments, "{\"path\":\"a.txt\"}");
    assert_eq!(calls[1].id, "call_beta");
    assert_eq!(calls[1].name, "bash");
    assert_eq!(calls[1].arguments, "{\"command\":\"ls\"}");
    assert_eq!(usage.and_then(|value| value.input_tokens), Some(10));
    assert_eq!(usage.and_then(|value| value.output_tokens), Some(20));
}
