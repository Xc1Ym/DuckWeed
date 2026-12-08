//! Integration tests for retry, backoff, rate limiting and the three timeouts.
//!
//! Every test talks to a throw-away loopback server that answers a fixed
//! sequence of replies, so no real endpoint or key is involved.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use harness_llm::{
    ApiFormat, ClientConfig, Error, LlmClient, Message, RequestPolicy, StreamEvent, ThinkingLevel,
    TimeoutKind,
};

/// One canned HTTP reply.
struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, &'static str)>,
    body: &'static str,
    /// Keep the connection open after the body instead of closing it, which
    /// simulates a stalled stream.
    stall: Option<Duration>,
}

fn ok_models() -> Reply {
    Reply {
        status: "200 OK",
        headers: vec![("Content-Type", "application/json")],
        body: r#"{"data":[{"id":"m"}]}"#,
        stall: None,
    }
}

fn rate_limited(retry_after: &'static str) -> Reply {
    Reply {
        status: "429 Too Many Requests",
        headers: vec![("Retry-After", retry_after)],
        body: r#"{"error":{"message":"slow down"}}"#,
        stall: None,
    }
}

fn server_error() -> Reply {
    Reply {
        status: "503 Service Unavailable",
        headers: Vec::new(),
        body: "upstream down",
        stall: None,
    }
}

fn unauthorized() -> Reply {
    Reply {
        status: "401 Unauthorized",
        headers: Vec::new(),
        body: r#"{"error":{"message":"bad key"}}"#,
        stall: None,
    }
}

/// One SSE event carrying a text delta, then nothing.
fn stalled_stream() -> Reply {
    Reply {
        status: "200 OK",
        headers: vec![("Content-Type", "text/event-stream")],
        body: "data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n",
        stall: Some(Duration::from_secs(3)),
    }
}

/// Read one full request (headers plus body) and return its request line.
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
    String::from_utf8_lossy(&buffer)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

/// How long the fake server waits for a connection before giving up, so a
/// client that stops retrying cannot hang the test binary.
const IDLE_TIMEOUT: Duration = Duration::from_secs(3);

/// Serve the replies in order, one connection each, and record request lines.
///
/// The handle is deliberately not joined: the recorded lines are the assertion
/// target, and a server that never sees the next connection simply times out.
fn serve(replies: Vec<Reply>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    listener
        .set_nonblocking(true)
        .expect("non-blocking listener");
    let port = listener.local_addr().expect("addr").port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorder = Arc::clone(&seen);
    std::thread::spawn(move || {
        let mut idle_since = Instant::now();
        for reply in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => {
                        stream.set_nonblocking(false).expect("blocking stream");
                        break stream;
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if idle_since.elapsed() > IDLE_TIMEOUT {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(error) => panic!("accept failed: {error}"),
                }
            };
            idle_since = Instant::now();
            recorder
                .lock()
                .expect("lock")
                .push(read_request(&mut stream));
            let mut head = format!("HTTP/1.1 {}\r\n", reply.status);
            for (name, value) in &reply.headers {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
            // No Content-Length: the body ends when the connection closes, which
            // keeps a stalled reply open for the client.
            head.push_str("Connection: close\r\n\r\n");
            stream.write_all(head.as_bytes()).expect("head");
            stream.write_all(reply.body.as_bytes()).expect("body");
            stream.flush().expect("flush");
            if let Some(stall) = reply.stall {
                std::thread::sleep(stall);
            }
        }
    });
    (port, seen)
}

/// Number of requests the fake server has answered so far.
fn requests(seen: &Arc<Mutex<Vec<String>>>) -> usize {
    seen.lock().expect("lock").len()
}

/// Fast policy: retries stay quick, and every timeout is long enough not to
/// fire unless a test shortens it.
fn policy() -> RequestPolicy {
    RequestPolicy {
        max_attempts: 3,
        backoff_base: Duration::from_millis(1),
        backoff_max: Duration::from_millis(5),
        min_interval: Duration::ZERO,
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(5),
        request_timeout: Duration::from_secs(5),
        generation_timeout: Duration::from_secs(5),
    }
}

fn client(port: u16, policy: RequestPolicy) -> LlmClient {
    LlmClient::with_policy(
        ClientConfig {
            api_format: ApiFormat::OpenAiChat,
            base_url: format!("http://127.0.0.1:{port}/v1"),
            api_key: "test-key".into(),
            model: "m".into(),
            system: None,
            max_tokens: None,
            thinking: ThinkingLevel::Off,
            tools: Vec::new(),
        },
        policy,
    )
    .expect("client")
}

#[tokio::test]
async fn retries_a_rate_limited_request() {
    let (port, seen) = serve(vec![rate_limited("0"), ok_models()]);
    let models = client(port, policy())
        .list_models()
        .await
        .expect("models after retry");
    assert_eq!(models, vec!["m".to_string()]);
    assert_eq!(requests(&seen), 2);
}

#[tokio::test]
async fn retries_a_server_error() {
    let (port, seen) = serve(vec![server_error(), ok_models()]);
    let models = client(port, policy())
        .list_models()
        .await
        .expect("models after retry");
    assert_eq!(models, vec!["m".to_string()]);
    assert_eq!(requests(&seen), 2);
}

#[tokio::test]
async fn does_not_retry_authentication_failures() {
    let (port, seen) = serve(vec![unauthorized(), ok_models()]);
    let error = client(port, policy())
        .list_models()
        .await
        .expect_err("401 must fail");
    assert!(matches!(error, Error::Api { status: 401, .. }), "{error}");
    assert_eq!(requests(&seen), 1);
}

#[tokio::test]
async fn stops_after_max_attempts() {
    let (port, seen) = serve(vec![server_error(), server_error(), ok_models()]);
    let mut policy = policy();
    policy.max_attempts = 2;
    let error = client(port, policy)
        .list_models()
        .await
        .expect_err("must give up");
    assert!(matches!(error, Error::Api { status: 503, .. }), "{error}");
    assert_eq!(requests(&seen), 2);
}

#[tokio::test]
async fn gives_up_when_the_retry_wait_exceeds_the_deadline() {
    let (port, seen) = serve(vec![rate_limited("30"), ok_models()]);
    let mut policy = policy();
    policy.request_timeout = Duration::from_secs(1);
    let error = client(port, policy)
        .list_models()
        .await
        .expect_err("must not wait past the deadline");
    assert!(matches!(error, Error::Api { status: 429, .. }), "{error}");
    assert!(error.to_string().contains("放弃重试"), "{error}");
    assert_eq!(requests(&seen), 1);
}

#[tokio::test]
async fn throttle_spaces_consecutive_requests() {
    let (port, seen) = serve(vec![ok_models(), ok_models()]);
    let mut policy = policy();
    policy.min_interval = Duration::from_millis(300);
    let client = client(port, policy);
    let started = Instant::now();
    client.list_models().await.expect("first");
    client.list_models().await.expect("second");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "second request left after {:?}",
        started.elapsed()
    );
    assert_eq!(requests(&seen), 2);
}

#[tokio::test]
async fn generation_deadline_cuts_the_stream() {
    let (port, seen) = serve(vec![stalled_stream()]);
    let mut policy = policy();
    policy.generation_timeout = Duration::from_millis(300);
    let mut stream = client(port, policy)
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");

    let mut deltas = Vec::new();
    let mut failure = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(text)) => deltas.push(text),
            Ok(_) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }

    assert_eq!(
        deltas,
        vec!["hi".to_string()],
        "partial output must survive"
    );
    assert_eq!(requests(&seen), 1, "a cut-off stream must not be retried");
    let error = failure.expect("deadline must end the stream");
    assert!(
        matches!(
            error,
            Error::Timeout {
                kind: TimeoutKind::Generation,
                seconds: 1
            }
        ),
        "{error}"
    );
}

#[tokio::test]
async fn read_timeout_ends_a_stalled_stream() {
    let (port, seen) = serve(vec![stalled_stream()]);
    let mut policy = policy();
    policy.read_timeout = Duration::from_millis(300);
    let mut stream = client(port, policy)
        .stream_chat(&[Message::user("hi")])
        .await
        .expect("stream");

    let mut deltas = Vec::new();
    let mut failure = None;
    while let Some(event) = stream.next().await {
        match event {
            Ok(StreamEvent::TextDelta(text)) => deltas.push(text),
            Ok(_) => {}
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }

    assert_eq!(deltas, vec!["hi".to_string()]);
    assert_eq!(requests(&seen), 1, "a stalled stream must not be retried");
    let error = failure.expect("stalled stream must fail");
    assert!(
        matches!(
            error,
            Error::Timeout {
                kind: TimeoutKind::Read,
                seconds: 1
            }
        ),
        "{error}"
    );
}
