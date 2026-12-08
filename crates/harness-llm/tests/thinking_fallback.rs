//! Tests for the automatic thinking-level fallback.
//!
//! Each test points the client at a throw-away loopback server that answers a
//! fixed sequence of replies, so a rejected `reasoning_effort` / thinking mode
//! can be exercised without touching a real endpoint.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use harness_llm::{
    ApiFormat, ClientConfig, Error, LlmClient, Message, RequestPolicy, StreamEvent,
    ThinkingFallback, ThinkingFallbackKind, ThinkingLevel,
};

/// How long the fake server waits for a connection before giving up.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Read one full request (headers plus body).
fn read_request(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let read = stream.read(&mut chunk).unwrap_or(0);
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&buffer).into_owned();
        let Some(head_end) = text.find("\r\n\r\n") else {
            continue;
        };
        let content_length = text[..head_end]
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("content-length") {
                    return None;
                }
                value.trim().parse::<usize>().ok()
            })
            .unwrap_or(0);
        if buffer.len() >= head_end + 4 + content_length {
            break;
        }
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

/// The JSON body of a captured request.
fn request_body(request: &str) -> serde_json::Value {
    let body = request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default();
    serde_json::from_str(body).expect("request body is JSON")
}

/// Serve `replies` in order, one connection each, and record the raw requests.
fn serve(replies: Vec<(&'static str, &'static str)>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener
        .set_nonblocking(true)
        .expect("non-blocking listener");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    std::thread::spawn(move || {
        for (status, body) in replies {
            let deadline = Instant::now() + IDLE_TIMEOUT;
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking stream");
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() > deadline {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            recorder
                .lock()
                .expect("lock")
                .push(read_request(&mut stream));
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(head.as_bytes()).expect("head");
            stream.write_all(body.as_bytes()).expect("body");
            stream.flush().expect("flush");
        }
    });
    (port, seen)
}

fn policy() -> RequestPolicy {
    RequestPolicy {
        max_attempts: 1,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        min_interval: Duration::ZERO,
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        generation_timeout: Duration::from_secs(5),
    }
}

fn client(port: u16, api_format: ApiFormat, thinking: ThinkingLevel) -> LlmClient {
    LlmClient::with_policy(
        ClientConfig {
            api_format,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "test-key".into(),
            model: "test-model".into(),
            system: None,
            max_tokens: None,
            thinking,
            tools: Vec::new(),
        },
        policy(),
    )
    .expect("client")
}

/// One chat-completions stream carrying `text`.
fn chat_stream(text: &'static str) -> (&'static str, &'static str) {
    let body: &'static str = Box::leak(
        format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{text}\"}}}}]}}\n\ndata: [DONE]\n\n"
        )
        .into_boxed_str(),
    );
    ("200 OK", body)
}

/// Minimal Anthropic stream: one text block, then the end of the message.
fn anthropic_stream() -> (&'static str, &'static str) {
    (
        "200 OK",
        concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n",
        ),
    )
}

/// A 400 that blames the requested reasoning effort.
fn effort_rejected() -> (&'static str, &'static str) {
    (
        "400 Bad Request",
        r#"{"error":{"message":"Unsupported value: 'reasoning_effort' does not support 'max'. Supported values are: 'low', 'medium', 'high'."}}"#,
    )
}

/// A 400 that blames the thinking protocol rather than the level.
fn adaptive_rejected() -> (&'static str, &'static str) {
    (
        "400 Bad Request",
        r#"{"error":{"message":"thinking.type: 'adaptive' is not supported for this model."}}"#,
    )
}

/// A 400 that blames the level: the model simply has no reasoning support.
fn reasoning_unsupported() -> (&'static str, &'static str) {
    (
        "400 Bad Request",
        r#"{"error":{"message":"reasoning is not supported for this model."}}"#,
    )
}

/// Drain a stream into its events.
async fn events(client: &LlmClient) -> Vec<StreamEvent> {
    let mut stream = client
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");
    let mut out = Vec::new();
    while let Some(event) = stream.next().await {
        out.push(event.expect("event"));
    }
    out
}

fn fallback_of(events: &[StreamEvent]) -> Option<ThinkingFallback> {
    events.iter().find_map(|event| match event {
        StreamEvent::ThinkingFallback(fallback) => Some(*fallback),
        _ => None,
    })
}

#[tokio::test]
async fn chat_downgrades_a_rejected_level_and_says_so() {
    let (port, seen) = serve(vec![effort_rejected(), chat_stream("hi")]);
    let client = client(port, ApiFormat::OpenAiChat, ThinkingLevel::Max);

    let events = events(&client).await;

    assert_eq!(
        fallback_of(&events),
        Some(ThinkingFallback {
            requested: ThinkingLevel::Max,
            effective: ThinkingLevel::Xhigh,
            kind: ThinkingFallbackKind::Level,
        })
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, StreamEvent::TextDelta(text) if text == "hi")),
        "the retried request must still stream its answer"
    );

    let captured = seen.lock().expect("lock");
    assert_eq!(captured.len(), 2, "one rejected attempt, one retry");
    assert_eq!(request_body(&captured[0])["reasoning_effort"], "max");
    assert_eq!(request_body(&captured[1])["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn a_downgrade_is_not_repeated_on_the_next_request() {
    let (port, seen) = serve(vec![
        effort_rejected(),
        chat_stream("first"),
        chat_stream("second"),
    ]);
    let client = client(port, ApiFormat::OpenAiChat, ThinkingLevel::Max);

    assert!(fallback_of(&events(&client).await).is_some());
    let second = events(&client).await;
    assert_eq!(
        fallback_of(&second),
        None,
        "the accepted level must be reused, not renegotiated"
    );

    let captured = seen.lock().expect("lock");
    assert_eq!(captured.len(), 3, "the second request needs no retry");
    assert_eq!(request_body(&captured[2])["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn rebuilding_the_client_keeps_the_accepted_level() {
    let (port, seen) = serve(vec![
        effort_rejected(),
        chat_stream("first"),
        chat_stream("second"),
    ]);
    let client = client(port, ApiFormat::OpenAiChat, ThinkingLevel::Max);
    assert!(fallback_of(&events(&client).await).is_some());

    // The CLI rebuilds the client for every prompt to attach memory/hook
    // context; that must not cost another rejected round-trip.
    let mut config = client.config().clone();
    config.system = Some("new prompt".to_string());
    let rebuilt = client.rebuild(config).expect("rebuild");

    assert_eq!(fallback_of(&events(&rebuilt).await), None);
    let captured = seen.lock().expect("lock");
    assert_eq!(captured.len(), 3);
    assert_eq!(request_body(&captured[2])["reasoning_effort"], "xhigh");
}

#[tokio::test]
async fn responses_downgrades_a_rejected_level() {
    let (port, seen) = serve(vec![
        effort_rejected(),
        (
            "200 OK",
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\nevent: response.completed\ndata: {\"type\":\"response.completed\"}\n\n",
        ),
    ]);
    let client = client(port, ApiFormat::OpenAiResponses, ThinkingLevel::Xhigh);

    let events = events(&client).await;

    assert_eq!(
        fallback_of(&events),
        Some(ThinkingFallback {
            requested: ThinkingLevel::Xhigh,
            effective: ThinkingLevel::High,
            kind: ThinkingFallbackKind::Level,
        })
    );
    let captured = seen.lock().expect("lock");
    assert_eq!(request_body(&captured[0])["reasoning"]["effort"], "xhigh");
    assert_eq!(request_body(&captured[1])["reasoning"]["effort"], "high");
}

#[tokio::test]
async fn anthropic_asks_for_adaptive_thinking_with_effort() {
    let (port, seen) = serve(vec![anthropic_stream()]);
    let client = client(port, ApiFormat::Anthropic, ThinkingLevel::Max);

    let events = events(&client).await;
    assert_eq!(fallback_of(&events), None, "the first request must work");

    let captured = seen.lock().expect("lock");
    let body = request_body(&captured[0]);
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["output_config"]["effort"], "max");
    assert!(
        body.get("budget_tokens").is_none() && body["thinking"].get("budget_tokens").is_none(),
        "the legacy budget must not be sent by default: {body}"
    );
}

#[tokio::test]
async fn anthropic_falls_back_to_the_legacy_budget_when_adaptive_is_rejected() {
    // Level stays the same; only the protocol changes, so the notice must not
    // claim a downgrade the user did not get.
    let (port, seen) = serve(vec![adaptive_rejected(), anthropic_stream()]);
    let client = client(port, ApiFormat::Anthropic, ThinkingLevel::High);

    let events = events(&client).await;

    assert_eq!(
        fallback_of(&events),
        Some(ThinkingFallback {
            requested: ThinkingLevel::High,
            effective: ThinkingLevel::High,
            kind: ThinkingFallbackKind::Protocol,
        })
    );
    let captured = seen.lock().expect("lock");
    let body = request_body(&captured[1]);
    assert_eq!(body["thinking"]["type"], "enabled");
    assert_eq!(body["thinking"]["budget_tokens"], 8192);
    assert!(
        body.get("output_config").is_none(),
        "adaptive-only field must be dropped: {body}"
    );
}

#[tokio::test]
async fn anthropic_gives_up_when_every_mode_is_rejected() {
    // One reply per rung: adaptive+max, adaptive+xhigh, adaptive without
    // effort, the legacy budget, and finally no thinking at all.
    let (port, seen) = serve(vec![
        reasoning_unsupported(),
        reasoning_unsupported(),
        reasoning_unsupported(),
        reasoning_unsupported(),
        reasoning_unsupported(),
    ]);
    let client = client(port, ApiFormat::Anthropic, ThinkingLevel::Max);

    let error = match client.stream_chat(&[Message::user("hi")]).await {
        Ok(_) => panic!("the last rung must surface the error"),
        Err(error) => error,
    };
    assert!(matches!(error, Error::Api { status: 400, .. }), "{error}");
    assert!(error.to_string().contains("reasoning"), "{error}");
    assert_eq!(seen.lock().expect("lock").len(), 5, "one attempt per rung");
}

#[tokio::test]
async fn an_unrelated_400_is_not_retried_with_less_thinking() {
    // A plain 400 is retried on the second candidate URL (see `url_fallback`),
    // so the server answers twice; both attempts keep the requested level.
    let (port, seen) = serve(vec![
        (
            "400 Bad Request",
            r#"{"error":{"message":"invalid tool schema"}}"#,
        ),
        (
            "400 Bad Request",
            r#"{"error":{"message":"invalid tool schema"}}"#,
        ),
    ]);
    let client = client(port, ApiFormat::OpenAiChat, ThinkingLevel::Max);

    let error = match client.stream_chat(&[Message::user("hi")]).await {
        Ok(_) => panic!("a schema error must surface unchanged"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("invalid tool schema"), "{error}");
    let captured = seen.lock().expect("lock");
    assert_eq!(
        captured.len(),
        2,
        "an unrelated 400 must not walk the ladder (only the URL fallback runs)"
    );
    for request in captured.iter() {
        assert_eq!(request_body(request)["reasoning_effort"], "max");
    }
}
