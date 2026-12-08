//! Streamable HTTP transport: one POST per JSON-RPC message.
//!
//! The server answers a POST either with a single JSON document or with an SSE
//! stream; both shapes are read here. The `Mcp-Session-Id` handed out by
//! `initialize` is echoed on every later request, and a `404` (session gone) is
//! reported as its own error so the client can re-handshake once.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use harness_llm::SseDecoder;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use super::config::redact_url;
use super::oauth::OAuthSession;
use super::protocol::{self, Incoming};

/// Largest response body accepted from a server.
const MAX_BODY_BYTES: u64 = 32 * 1024 * 1024;
/// How much of an error body is quoted back to the user.
const ERROR_BODY_CHARS: usize = 400;

/// Why one HTTP exchange failed.
#[derive(Debug)]
pub(crate) enum HttpError {
    /// Anything else; already sanitized for display.
    Failed(String),
    /// The server dropped our session; a fresh handshake is required.
    SessionExpired,
}

/// A Streamable HTTP endpoint.
pub(crate) struct HttpTransport {
    client: reqwest::Client,
    url: String,
    headers: HeaderMap,
    /// OAuth 2.1 session; used only when no static `Authorization` header is
    /// configured (a static header always wins).
    oauth: Option<Arc<OAuthSession>>,
    session: AsyncMutex<Option<String>>,
    protocol: AsyncMutex<Option<String>>,
    next_id: AtomicU64,
    tools_changed: AtomicBool,
}

impl HttpTransport {
    pub(crate) fn new(
        url: &str,
        headers: &std::collections::BTreeMap<String, String>,
        oauth: Option<Arc<OAuthSession>>,
    ) -> Result<Self, String> {
        let mut header_map = HeaderMap::new();
        for (name, value) in headers {
            let name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| format!("请求头名称 {name} 无效：{error}"))?;
            let value = HeaderValue::from_str(value)
                .map_err(|error| format!("请求头 {name} 的值无效：{error}"))?;
            header_map.insert(name, value);
        }
        let client = reqwest::Client::builder()
            .user_agent(concat!("duckweed-mcp/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|error| format!("创建 HTTP 客户端失败：{error}"))?;
        Ok(Self {
            client,
            url: url.to_string(),
            headers: header_map,
            oauth,
            session: AsyncMutex::new(None),
            protocol: AsyncMutex::new(None),
            next_id: AtomicU64::new(1),
            tools_changed: AtomicBool::new(false),
        })
    }

    /// Send one request and wait for its answer.
    pub(crate) async fn send(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, HttpError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body = protocol::request(id, method, params);
        let messages = self.post(body, timeout).await?;
        for message in messages {
            match protocol::classify(&message) {
                Incoming::Response {
                    id: answer_id,
                    outcome,
                } if answer_id == id => {
                    return outcome.map_err(|error| HttpError::Failed(error.to_string()));
                }
                Incoming::Notification { method } => self.note_notification(&method),
                // A server request cannot be answered on this response stream;
                // the answer would need a second POST, which no server relies on
                // for the tools surface.
                _ => {}
            }
        }
        Err(HttpError::Failed(format!(
            "{method} 的响应里没有 id 为 {id} 的结果"
        )))
    }

    /// Send a notification; nothing is awaited.
    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let body = protocol::notification(method, params);
        self.post(body, Duration::from_secs(10))
            .await
            .map(|_| ())
            .map_err(|error| match error {
                HttpError::Failed(message) => message,
                HttpError::SessionExpired => "会话已过期".to_string(),
            })
    }

    /// Remember the revision the server negotiated, sent on every later request.
    pub(crate) async fn set_protocol(&self, version: &str) {
        *self.protocol.lock().await = Some(version.to_string());
    }

    /// Whether the server announced a changed tool list since the last call.
    pub(crate) fn take_tools_changed(&self) -> bool {
        self.tools_changed.swap(false, Ordering::Relaxed)
    }

    /// End the session; best effort, since the process may already be gone.
    pub(crate) async fn shutdown(&self) {
        let session = self.session.lock().await.clone();
        let Some(session) = session else {
            return;
        };
        let _ = self
            .client
            .delete(&self.url)
            .header("Mcp-Session-Id", session)
            .timeout(Duration::from_secs(2))
            .send()
            .await;
    }

    fn note_notification(&self, method: &str) {
        if method == "notifications/tools/list_changed" {
            self.tools_changed.store(true, Ordering::Relaxed);
        }
    }

    async fn post(&self, body: Value, timeout: Duration) -> Result<Vec<Value>, HttpError> {
        // One retry after an OAuth refresh (or after the first 401 shows that
        // the server needs authentication at all).
        let mut auth_retry = true;
        loop {
            let mut request = self
                .client
                .post(&self.url)
                .header(CONTENT_TYPE, "application/json")
                // Both shapes are required by the specification; a server may
                // answer with either.
                .header(ACCEPT, "application/json, text/event-stream")
                .headers(self.headers.clone())
                .json(&body);
            if !self.headers.contains_key(AUTHORIZATION) {
                if let Some(oauth) = &self.oauth {
                    let header = oauth
                        .authorization_header()
                        .await
                        .map_err(HttpError::Failed)?;
                    request = request.header(AUTHORIZATION, header);
                }
            }
            if let Some(session) = self.session.lock().await.clone() {
                request = request.header("Mcp-Session-Id", session);
            }
            if let Some(version) = self.protocol.lock().await.clone() {
                request = request.header("MCP-Protocol-Version", version);
            }

            let response = tokio::time::timeout(timeout, request.send())
                .await
                .map_err(|_| HttpError::Failed(format!("请求超时（{} 秒）", timeout.as_secs())))?
                .map_err(|error| {
                    HttpError::Failed(format!("请求失败：{}", sanitize(&error.to_string())))
                })?;

            if let Some(session) = response
                .headers()
                .get("Mcp-Session-Id")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string)
            {
                *self.session.lock().await = Some(session);
            }
            let status = response.status();
            if status.as_u16() == 401 && auth_retry {
                auth_retry = false;
                if let Some(oauth) = &self.oauth {
                    let header = oauth
                        .refresh_after_unauthorized()
                        .await
                        .map_err(HttpError::Failed)?;
                    if !header.is_empty() {
                        continue;
                    }
                }
                return Err(HttpError::Failed(
                    "服务器要求认证（HTTP 401）。请在 MCP 配置里为它加 \"oauth\": {} 后重试；\
                     如果该服务器使用静态令牌，请配置 Authorization 请求头。"
                        .to_string(),
                ));
            }
            if status.as_u16() == 404 && self.session.lock().await.is_some() {
                *self.session.lock().await = None;
                return Err(HttpError::SessionExpired);
            }
            if status.as_u16() == 202 {
                return Ok(Vec::new());
            }
            let content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            let declared = response.content_length().unwrap_or(0);
            if declared > MAX_BODY_BYTES {
                return Err(HttpError::Failed(format!("响应体过大（{declared} 字节）")));
            }
            let bytes = tokio::time::timeout(timeout, response.bytes())
                .await
                .map_err(|_| {
                    HttpError::Failed(format!("读取响应超时（{} 秒）", timeout.as_secs()))
                })?
                .map_err(|error| HttpError::Failed(format!("读取响应失败：{error}")))?;
            if bytes.len() as u64 > MAX_BODY_BYTES {
                return Err(HttpError::Failed(format!(
                    "响应体过大（{} 字节）",
                    bytes.len()
                )));
            }
            let text = String::from_utf8_lossy(&bytes);

            if !status.is_success() {
                let snippet: String = text.chars().take(ERROR_BODY_CHARS).collect();
                return Err(HttpError::Failed(format!(
                    "HTTP {}：{}",
                    status.as_u16(),
                    sanitize(snippet.trim())
                )));
            }

            if content_type.contains("text/event-stream") {
                return Ok(decode_events(&text));
            }
            return match serde_json::from_str::<Value>(&text) {
                Ok(Value::Array(items)) => Ok(items),
                Ok(value) => Ok(vec![value]),
                Err(error) => Err(HttpError::Failed(format!("响应不是 JSON：{error}"))),
            };
        }
    }
}

/// Decode an SSE body into the JSON values it carries.
fn decode_events(body: &str) -> Vec<Value> {
    let mut decoder = SseDecoder::new();
    let mut events = decoder.push(body.as_bytes());
    if let Some(event) = decoder.finish() {
        events.push(event);
    }
    events
        .into_iter()
        .filter_map(|event| serde_json::from_str::<Value>(&event.data).ok())
        .collect()
}

/// Strip query strings and fragments, so a token embedded in the URL never
/// reaches the UI or a log line.
fn sanitize(text: &str) -> String {
    text.split_whitespace()
        .map(|token| {
            if token.starts_with("http://") || token.starts_with("https://") {
                redact_url(token)
            } else {
                token.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Answer exactly one HTTP request with a canned response.
    fn serve(status: &str, content_type: &str, body: &'static str, extra: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (status, content_type, extra) = (status.to_string(), content_type.to_string(), extra);
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        });
        port
    }

    #[tokio::test]
    async fn reads_a_plain_json_answer() {
        let port = serve(
            "200 OK",
            "application/json",
            r#"{"jsonrpc":"2.0","id":1,"result":{"ok":true}}"#,
            "",
        );
        let transport = HttpTransport::new(
            &format!("http://127.0.0.1:{port}/mcp"),
            &Default::default(),
            None,
        )
        .expect("transport");
        let result = transport
            .send("initialize", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect("result");
        assert_eq!(result["ok"], true);
    }

    #[tokio::test]
    async fn reads_an_sse_answer_and_ignores_other_events() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n";
        let port = serve("200 OK", "text/event-stream", body, "");
        let transport = HttpTransport::new(
            &format!("http://127.0.0.1:{port}/mcp"),
            &Default::default(),
            None,
        )
        .expect("transport");
        let result = transport
            .send("tools/list", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect("result");
        assert!(result["tools"].is_array());
        assert!(transport.take_tools_changed(), "notification must be seen");
    }

    #[tokio::test]
    async fn reports_the_status_of_a_failed_request() {
        let port = serve("401 Unauthorized", "text/plain", "no token", "");
        let transport = HttpTransport::new(
            &format!("http://127.0.0.1:{port}/mcp?token=secret"),
            &Default::default(),
            None,
        )
        .expect("transport");
        let error = transport
            .send("tools/list", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect_err("must fail");
        match error {
            HttpError::Failed(message) => {
                assert!(message.contains("HTTP 401"), "{message}");
                assert!(!message.contains("secret"), "{message}");
            }
            HttpError::SessionExpired => panic!("401 is not a session expiry"),
        }
    }

    #[tokio::test]
    async fn keeps_the_session_id_and_reports_expiry() {
        // Three exchanges: the handshake hands out a session, the next request
        // must echo it, and a 404 must be reported as an expired session.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let read_headers = |stream: &mut std::net::TcpStream| {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 1024];
                while !String::from_utf8_lossy(&buffer).contains("\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                    }
                }
                String::from_utf8_lossy(&buffer).into_owned()
            };
            let respond = |stream: &mut std::net::TcpStream, head: String, body: String| {
                let _ = stream.write_all(
                    format!(
                        "{head}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                );
                let _ = stream.flush();
            };

            let (mut stream, _) = listener.accept().expect("accept");
            read_headers(&mut stream);
            respond(
                &mut stream,
                "HTTP/1.1 200 OK\r\nMcp-Session-Id: session-1\r\n".to_string(),
                r#"{"jsonrpc":"2.0","id":1,"result":{}}"#.to_string(),
            );

            let (mut stream, _) = listener.accept().expect("accept");
            let headers = read_headers(&mut stream);
            let seen = headers
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("mcp-session-id:"))
                .map(|line| line.split_once(':').expect("header").1.trim().to_string())
                .unwrap_or_default();
            respond(
                &mut stream,
                "HTTP/1.1 200 OK\r\n".to_string(),
                format!(r#"{{"jsonrpc":"2.0","id":2,"result":{{"session":"{seen}"}}}}"#),
            );

            let (mut stream, _) = listener.accept().expect("accept");
            read_headers(&mut stream);
            respond(
                &mut stream,
                "HTTP/1.1 404 Not Found\r\n".to_string(),
                String::new(),
            );
        });

        let transport = HttpTransport::new(
            &format!("http://127.0.0.1:{port}/mcp"),
            &Default::default(),
            None,
        )
        .expect("transport");
        transport
            .send("initialize", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect("initialize");
        let echoed = transport
            .send("tools/list", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect("tools/list");
        assert_eq!(echoed["session"], "session-1");

        let error = transport
            .send("tools/list", serde_json::json!({}), Duration::from_secs(5))
            .await
            .expect_err("404 must fail");
        assert!(matches!(error, HttpError::SessionExpired));
    }

    #[test]
    fn sanitize_drops_url_queries() {
        let text = sanitize("error for https://example.com/mcp?token=abc failed");
        assert!(!text.contains("abc"), "{text}");
        assert!(text.contains("https://example.com/mcp"), "{text}");
    }
}
