//! Tool calls must not disappear when a gateway closes the stream early.
//!
//! Chat Completions providers are supposed to send `data: [DONE]`, but some
//! compatible gateways simply close the connection after `finish_reason` (or
//! even without it). The parser flushes the calls it has instead of ending the
//! round as if the model had produced a final answer.

use std::io::{Read, Write};
use std::net::TcpListener;

use futures_util::StreamExt;
use harness_llm::{
    ApiFormat, ClientConfig, LlmClient, Message, RequestPolicy, StreamEvent, ThinkingLevel,
};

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

fn client(port: u16) -> LlmClient {
    LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "k".into(),
            model: "m".into(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client")
}

#[tokio::test]
async fn chat_flushes_tool_calls_when_done_marker_is_missing() {
    let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a.txt\\\"}\"}}]}}]}\n\n";
    let mut stream = client(serve_once(body.to_string()))
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");

    let mut calls = Vec::new();
    let mut done = false;
    while let Some(event) = stream.next().await {
        match event.expect("event") {
            StreamEvent::ToolCall(call) => calls.push(call),
            StreamEvent::Done => done = true,
            _ => {}
        }
    }

    assert!(done, "a truncated stream must still finish cleanly");
    assert_eq!(calls.len(), 1, "the tool call must not be lost");
    assert_eq!(calls[0].id, "call_1");
    assert_eq!(calls[0].arguments, "{\"path\":\"a.txt\"}");
}
