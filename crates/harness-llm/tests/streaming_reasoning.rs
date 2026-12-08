//! Integration tests: reasoning blocks survive streaming for every wire format.
//!
//! A reasoning turn is only useful if the text *and* the provider's opaque
//! proof (Anthropic signature, Responses `encrypted_content`) reach the caller:
//! the next request has to replay both verbatim.

use std::io::{Read, Write};
use std::net::TcpListener;

use futures_util::StreamExt;
use harness_llm::{
    ApiFormat, ClientConfig, LlmClient, Message, Reasoning, RequestPolicy, StreamEvent,
    ThinkingLevel,
};
use serde_json::{json, Value};

fn push_sse(body: &mut String, event: Option<&str>, data: Value) {
    if let Some(event) = event {
        body.push_str("event: ");
        body.push_str(event);
        body.push('\n');
    }
    body.push_str("data: ");
    body.push_str(&data.to_string());
    body.push_str("\n\n");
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

fn client(format: ApiFormat, port: u16) -> LlmClient {
    LlmClient::with_policy(
        ClientConfig {
            api_format: format,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "test-key".into(),
            model: "m".into(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::High,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client")
}

/// Collect events, returning the reasoning blocks in stream order.
async fn collect(client: LlmClient) -> Vec<Reasoning> {
    let mut stream = client
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");
    let mut blocks = Vec::new();
    while let Some(event) = stream.next().await {
        match event.expect("stream event") {
            StreamEvent::Reasoning(block) => blocks.push(block),
            StreamEvent::Done => break,
            _ => {}
        }
    }
    blocks
}

#[tokio::test]
async fn chat_streams_reasoning_content() {
    let mut body = String::new();
    push_sse(
        &mut body,
        None,
        json!({"choices": [{"delta": {"reasoning_content": "check the "}}]}),
    );
    push_sse(
        &mut body,
        None,
        json!({"choices": [{"delta": {"reasoning_content": "input"}}]}),
    );
    push_sse(
        &mut body,
        None,
        json!({"choices": [{"delta": {"content": "answer"}}]}),
    );
    push_sse(
        &mut body,
        None,
        json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
    );
    body.push_str("data: [DONE]\n\n");

    let blocks = collect(client(ApiFormat::OpenAiChat, serve_once(body))).await;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text, "check the input");
    assert_eq!(blocks[0].format, ApiFormat::OpenAiChat);
    assert!(!blocks[0].replayable());
}

#[tokio::test]
async fn anthropic_streams_thinking_with_its_signature() {
    let mut body = String::new();
    push_sse(
        &mut body,
        Some("message_start"),
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 3}}}),
    );
    push_sse(
        &mut body,
        Some("content_block_start"),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
    );
    push_sse(
        &mut body,
        Some("content_block_delta"),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "plan the call"}}),
    );
    push_sse(
        &mut body,
        Some("content_block_delta"),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "sig-abc"}}),
    );
    push_sse(
        &mut body,
        Some("content_block_stop"),
        json!({"type": "content_block_stop", "index": 0}),
    );
    push_sse(
        &mut body,
        Some("message_stop"),
        json!({"type": "message_stop"}),
    );

    let blocks = collect(client(ApiFormat::Anthropic, serve_once(body))).await;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text, "plan the call");
    assert_eq!(blocks[0].format, ApiFormat::Anthropic);
    assert_eq!(blocks[0].signature.as_deref(), Some("sig-abc"));
}

#[tokio::test]
async fn responses_streams_encrypted_reasoning_item() {
    let mut body = String::new();
    push_sse(
        &mut body,
        Some("response.output_item.added"),
        json!({"type": "response.output_item.added", "item": {"id": "rs_1", "type": "reasoning", "summary": []}}),
    );
    push_sse(
        &mut body,
        Some("response.reasoning_summary_text.delta"),
        json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1", "delta": "look up the file"}),
    );
    push_sse(
        &mut body,
        Some("response.output_item.done"),
        json!({
            "type": "response.output_item.done",
            "item": {
                "id": "rs_1",
                "type": "reasoning",
                "summary": [{"type": "summary_text", "text": "look up the file"}],
                "encrypted_content": "enc-1",
            },
        }),
    );
    push_sse(
        &mut body,
        Some("response.completed"),
        json!({"type": "response.completed", "response": {"output": [], "usage": {}}}),
    );

    let blocks = collect(client(ApiFormat::OpenAiResponses, serve_once(body))).await;
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0].text, "look up the file");
    assert_eq!(blocks[0].id.as_deref(), Some("rs_1"));
    assert_eq!(blocks[0].signature.as_deref(), Some("enc-1"));
    assert!(blocks[0].replayable());
}
