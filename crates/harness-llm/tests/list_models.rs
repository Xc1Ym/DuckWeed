//! Integration test: model listing against a one-shot local HTTP server.

use std::io::{Read, Write};
use std::net::TcpListener;

use harness_llm::{ApiFormat, ClientConfig, LlmClient, RequestPolicy, ThinkingLevel};

#[tokio::test]
async fn lists_models_from_openai_endpoint() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 2048];
        let _ = stream.read(&mut buffer);
        let body = r#"{"data":[{"id":"model-b"},{"id":"model-a"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).expect("write");
    });

    let client = LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "test-key".into(),
            model: String::new(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client");

    let models = client.list_models().await.expect("models");
    assert_eq!(models, vec!["model-a".to_string(), "model-b".to_string()]);
    handle.join().expect("server thread");
}

#[tokio::test]
async fn retries_v1_candidate_for_custom_prefix_base() {
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_server = Arc::clone(&seen);
    let handle = std::thread::spawn(move || {
        for attempt in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 2048];
            let read = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let path = request.lines().next().unwrap_or("").to_string();
            seen_server.lock().expect("lock").push(path);
            let (status, body) = if attempt == 0 {
                ("404 Not Found", "not here")
            } else {
                ("200 OK", r#"{"data":[{"id":"zen-model"}]}"#)
            };
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).expect("write");
        }
    });

    let client = LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/zen/go"),
            api_key: "test-key".into(),
            model: String::new(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client");

    let models = client.list_models().await.expect("models");
    assert_eq!(models, vec!["zen-model".to_string()]);
    let seen = seen.lock().expect("lock").clone();
    assert!(seen[0].contains("/zen/go/models"), "saw: {seen:?}");
    assert!(seen[1].contains("/zen/go/v1/models"), "saw: {seen:?}");
    handle.join().expect("server thread");
}

#[tokio::test]
async fn sends_opencode_session_header() {
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let captured: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let captured_server = Arc::clone(&captured);
    let handle = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept");
        let mut buffer = [0u8; 4096];
        let read = stream.read(&mut buffer).unwrap_or(0);
        let request = String::from_utf8_lossy(&buffer[..read]).to_string();
        *captured_server.lock().expect("lock") = request.to_lowercase();
        let body = r#"{"data":[{"id":"m"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(response.as_bytes()).expect("write");
    });

    // Contains "opencode.ai" so the client enables the gateway session header,
    // while the actual TCP connection stays local.
    let client = LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/opencode.ai/v1"),
            api_key: "test-key".into(),
            model: String::new(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        RequestPolicy::defaults(),
    )
    .expect("client");

    let models = client.list_models().await.expect("models");
    assert_eq!(models, vec!["m".to_string()]);
    handle.join().expect("server thread");
    let request = captured.lock().expect("lock").clone();
    assert!(
        request.contains("x-opencode-session:"),
        "request headers: {request}"
    );
}
