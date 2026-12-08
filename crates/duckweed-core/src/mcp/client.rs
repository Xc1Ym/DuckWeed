//! One connected MCP server: handshake, tool listing and tool calls.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{json, Value};

use super::config::Endpoint;
use super::http::{HttpError, HttpTransport};
use super::oauth::OAuthSession;
use super::protocol::{self, McpPrompt, McpResource, McpTool, ResourceTemplate};
use super::stdio::StdioTransport;

/// Request timeout when neither the server entry nor the environment says otherwise.
const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Upper bound for `DUCKWEED_MCP_TIMEOUT_SECS`.
const TIMEOUT_LIMIT_SECS: u64 = 3_600;
/// Server instructions kept for the system prompt.
const MAX_INSTRUCTIONS_CHARS: usize = 2_000;
/// Safety net for a server that keeps handing out pagination cursors.
const MAX_TOOL_PAGES: usize = 50;
/// Marker for "the server forgot our session", which is worth one retry.
const SESSION_EXPIRED: &str = "MCP 会话已过期";
/// Internal marker: the server rejected the `initialize` handshake, which means
/// it may speak the stateless revision instead.
const UNSUPPORTED_INITIALIZE: &str = "mcp-initialize-unsupported";
/// Latest stateless MCP revision this client knows how to address.
const STATELESS_VERSION: &str = "2026-07-28";

/// Default per-request timeout, overridable with `DUCKWEED_MCP_TIMEOUT_SECS`.
pub(crate) fn default_timeout() -> Duration {
    static SECS: OnceLock<u64> = OnceLock::new();
    Duration::from_secs(*SECS.get_or_init(|| {
        std::env::var("DUCKWEED_MCP_TIMEOUT_SECS")
            .ok()
            .and_then(|raw| raw.trim().parse::<u64>().ok())
            .filter(|seconds| (1..=TIMEOUT_LIMIT_SECS).contains(seconds))
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
    }))
}

/// What the server told us about itself during the handshake.
#[derive(Clone, Debug, Default)]
pub struct ServerMeta {
    pub name: Option<String>,
    pub version: Option<String>,
    pub protocol: Option<String>,
    pub instructions: Option<String>,
    /// The server declared a `resources` capability.
    pub has_resources: bool,
    /// The server declared a `prompts` capability.
    pub has_prompts: bool,
}

enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

/// A live connection to one server.
pub(crate) struct McpClient {
    name: String,
    transport: Transport,
    meta: Mutex<ServerMeta>,
    timeout: Duration,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("name", &self.name)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Start the transport and negotiate the protocol.
    ///
    /// Legacy servers are opened with `initialize`. A server that rejects the
    /// handshake, or one configured with a forced revision, is spoken to in the
    /// stateless mode instead (no `initialize`, no session; the revision travels
    /// in the `MCP-Protocol-Version` header for HTTP).
    /// Test-only convenience wrapper without protocol/OAuth options. Unix only:
    /// the stdio tests drive the mock server through bash.
    #[cfg(all(test, unix))]
    pub(crate) async fn connect(
        name: &str,
        endpoint: &Endpoint,
        workspace: &Path,
        timeout: Duration,
    ) -> Result<Self, String> {
        Self::connect_with(name, endpoint, workspace, timeout, None, None).await
    }

    /// Connect with an optional forced protocol revision and OAuth session.
    pub(crate) async fn connect_with(
        name: &str,
        endpoint: &Endpoint,
        workspace: &Path,
        timeout: Duration,
        protocol: Option<&str>,
        oauth: Option<Arc<OAuthSession>>,
    ) -> Result<Self, String> {
        let oauth = oauth;
        if let Some(version) = protocol {
            let transport = spawn_transport(endpoint, workspace, oauth.clone())?;
            let client = Self {
                name: name.to_string(),
                transport,
                meta: Mutex::new(ServerMeta::default()),
                timeout,
            };
            client.stateless_handshake(version).await?;
            return Ok(client);
        }
        let transport = spawn_transport(endpoint, workspace, oauth.clone())?;
        let client = Self {
            name: name.to_string(),
            transport,
            meta: Mutex::new(ServerMeta::default()),
            timeout,
        };
        match client.handshake().await {
            Ok(()) => Ok(client),
            Err(error) if error == UNSUPPORTED_INITIALIZE => {
                // A stateless server may exit when it does not understand
                // `initialize`, so start a fresh transport for the retry.
                client.shutdown().await;
                let transport = spawn_transport(endpoint, workspace, oauth)?;
                let client = Self {
                    name: name.to_string(),
                    transport,
                    meta: Mutex::new(ServerMeta::default()),
                    timeout,
                };
                client.stateless_handshake(STATELESS_VERSION).await?;
                Ok(client)
            }
            Err(error) => {
                client.shutdown().await;
                Err(error)
            }
        }
    }

    /// Server identity and instructions from `initialize`.
    pub(crate) fn meta(&self) -> ServerMeta {
        self.meta
            .lock()
            .map(|meta| meta.clone())
            .unwrap_or_default()
    }

    /// Every tool the server advertises, following pagination.
    pub(crate) async fn list_tools(&self) -> Result<Vec<McpTool>, String> {
        let mut tools: Vec<McpTool> = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            let result = self.send("tools/list", params).await?;
            let (page, next) = protocol::parse_tools(&self.name, &result);
            tools.extend(page);
            match next {
                None => return Ok(tools),
                Some(next) if seen.contains(&next) => {
                    return Err(format!("tools/list 重复返回游标 {next}，已停止分页"))
                }
                Some(next) => {
                    seen.push(next.clone());
                    cursor = Some(next);
                }
            }
        }
        Err(format!("tools/list 分页超过 {MAX_TOOL_PAGES} 页，已停止"))
    }

    /// Run one tool and return the raw `CallToolResult`.
    pub(crate) async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        self.send(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        )
        .await
    }

    /// Every resource the server advertises, following pagination.
    pub(crate) async fn list_resources(&self) -> Result<Vec<McpResource>, String> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = page_params(&cursor);
            let result = self.send("resources/list", params).await?;
            let (page, next) = protocol::parse_resources(&self.name, &result);
            items.extend(page);
            match next {
                None => return Ok(items),
                Some(next) if seen.contains(&next) => return Ok(items),
                Some(next) => {
                    seen.push(next.clone());
                    cursor = Some(next);
                }
            }
        }
        Ok(items)
    }

    /// Every resource template the server advertises.
    pub(crate) async fn list_resource_templates(&self) -> Result<Vec<ResourceTemplate>, String> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = page_params(&cursor);
            let result = self.send("resources/templates/list", params).await?;
            let (page, next) = protocol::parse_resource_templates(&self.name, &result);
            items.extend(page);
            match next {
                None => return Ok(items),
                Some(next) if seen.contains(&next) => return Ok(items),
                Some(next) => {
                    seen.push(next.clone());
                    cursor = Some(next);
                }
            }
        }
        Ok(items)
    }

    /// Every prompt template the server advertises.
    pub(crate) async fn list_prompts(&self) -> Result<Vec<McpPrompt>, String> {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        let mut seen: Vec<String> = Vec::new();
        for _ in 0..MAX_TOOL_PAGES {
            let params = page_params(&cursor);
            let result = self.send("prompts/list", params).await?;
            let (page, next) = protocol::parse_prompts(&self.name, &result);
            items.extend(page);
            match next {
                None => return Ok(items),
                Some(next) if seen.contains(&next) => return Ok(items),
                Some(next) => {
                    seen.push(next.clone());
                    cursor = Some(next);
                }
            }
        }
        Ok(items)
    }

    /// Read one resource by URI.
    pub(crate) async fn read_resource(&self, uri: &str) -> Result<Value, String> {
        self.send("resources/read", json!({ "uri": uri })).await
    }

    /// Render one prompt template with its arguments.
    pub(crate) async fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, String> {
        let params = match arguments {
            Value::Object(map) if !map.is_empty() => json!({ "name": name, "arguments": map }),
            _ => json!({ "name": name }),
        };
        self.send("prompts/get", params).await
    }

    /// Whether the server announced a changed tool list since the last call.
    pub(crate) fn take_tools_changed(&self) -> bool {
        match &self.transport {
            Transport::Stdio(transport) => transport.take_tools_changed(),
            Transport::Http(transport) => transport.take_tools_changed(),
        }
    }

    pub(crate) async fn shutdown(&self) {
        match &self.transport {
            Transport::Stdio(transport) => transport.shutdown().await,
            Transport::Http(transport) => transport.shutdown().await,
        }
    }

    async fn handshake(&self) -> Result<(), String> {
        let result = match self
            .request("initialize", protocol::initialize_params())
            .await
        {
            Ok(result) => result,
            Err(error) if initialize_unsupported(&error) => {
                return Err(UNSUPPORTED_INITIALIZE.to_string());
            }
            Err(error) => return Err(error),
        };
        let protocol_version = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(protocol::PROTOCOL_VERSION)
            .to_string();
        if let Transport::Http(transport) = &self.transport {
            transport.set_protocol(&protocol_version).await;
        }
        self.store_meta(&result, Some(protocol_version));
        // Best effort: a server that ignores the notification still works.
        let _ = self.notify("notifications/initialized", json!({})).await;
        Ok(())
    }

    /// Open a stateless conversation: no `initialize`, no session, no
    /// `notifications/initialized`; a best-effort `server/discover` supplies the
    /// server identity when the revision defines it.
    async fn stateless_handshake(&self, version: &str) -> Result<(), String> {
        if let Transport::Http(transport) = &self.transport {
            transport.set_protocol(version).await;
        }
        let discover = json!({
            "_meta": {
                "protocolVersion": version,
                "clientInfo": {
                    "name": "duckweed",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        });
        let result = self
            .request("server/discover", discover)
            .await
            .unwrap_or(Value::Null);
        self.store_meta(&result, Some(version.to_string()));
        Ok(())
    }

    /// Copy identity, instructions and capabilities into [`ServerMeta`].
    fn store_meta(&self, result: &Value, protocol_version: Option<String>) {
        let (has_resources, has_prompts) = protocol::capabilities(result);
        let instructions = result
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| clip_text(text, MAX_INSTRUCTIONS_CHARS));
        if let Ok(mut meta) = self.meta.lock() {
            if protocol_version.is_some() {
                meta.protocol = protocol_version;
            }
            let server_info = result.get("serverInfo");
            if let Some(name) = server_info
                .and_then(|info| info.get("name"))
                .and_then(Value::as_str)
            {
                meta.name = Some(name.to_string());
            }
            if let Some(version) = server_info
                .and_then(|info| info.get("version"))
                .and_then(Value::as_str)
            {
                meta.version = Some(version.to_string());
            }
            if instructions.is_some() {
                meta.instructions = instructions;
            }
            if has_resources {
                meta.has_resources = true;
            }
            if has_prompts {
                meta.has_prompts = true;
            }
        }
    }

    /// Send a request, re-handshaking once when an HTTP session expired.
    async fn send(&self, method: &str, params: Value) -> Result<Value, String> {
        match self.request(method, params.clone()).await {
            Err(error) if error == SESSION_EXPIRED => {
                self.handshake().await?;
                self.request(method, params).await
            }
            other => other,
        }
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        match &self.transport {
            Transport::Stdio(transport) => transport.send(method, params, self.timeout).await,
            Transport::Http(transport) => transport
                .send(method, params, self.timeout)
                .await
                .map_err(|error| match error {
                    HttpError::Failed(message) => message,
                    HttpError::SessionExpired => SESSION_EXPIRED.to_string(),
                }),
        }
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        match &self.transport {
            Transport::Stdio(transport) => transport.notify(method, params).await,
            Transport::Http(transport) => transport.notify(method, params).await,
        }
    }
}

/// Build a pagination parameter object.
fn page_params(cursor: &Option<String>) -> Value {
    match cursor {
        Some(cursor) => json!({ "cursor": cursor }),
        None => json!({}),
    }
}

/// Clip helper; mirrors the one used for instructions.
fn clip_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut clipped: String = text.chars().take(max).collect();
    clipped.push_str("…（已截断）");
    clipped
}

/// Whether an `initialize` failure means "try the stateless revision".
fn initialize_unsupported(error: &str) -> bool {
    error.contains("JSON-RPC 错误 -32601")
        || error.contains("JSON-RPC 错误 -32602")
        || error.starts_with("HTTP 400")
        || error.starts_with("HTTP 404")
}

fn spawn_transport(
    endpoint: &Endpoint,
    workspace: &Path,
    oauth: Option<Arc<OAuthSession>>,
) -> Result<Transport, String> {
    match endpoint {
        Endpoint::Stdio {
            command,
            args,
            env,
            cwd,
        } => Ok(Transport::Stdio(StdioTransport::spawn(
            command,
            args,
            env,
            cwd.as_deref(),
            workspace,
        )?)),
        Endpoint::Http { url, headers } => {
            Ok(Transport::Http(HttpTransport::new(url, headers, oauth)?))
        }
        Endpoint::Invalid(reason) => Err(reason.clone()),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::mcp::testing::{dead_endpoint, mock_endpoint};

    #[tokio::test]
    async fn handshakes_lists_and_calls_over_stdio() {
        let client = McpClient::connect(
            "demo",
            &mock_endpoint(),
            Path::new("."),
            Duration::from_secs(10),
        )
        .await
        .expect("connect");

        let meta = client.meta();
        assert_eq!(meta.name.as_deref(), Some("mock"));
        assert_eq!(meta.version.as_deref(), Some("1.0"));
        assert_eq!(meta.protocol.as_deref(), Some("2025-06-18"));
        assert_eq!(meta.instructions.as_deref(), Some("只在测试里使用"));

        let tools = client.list_tools().await.expect("tools");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].exposed, "mcp__demo__echo");
        assert!(tools[0].read_only);
        assert_eq!(tools[1].exposed, "mcp__demo__boom");
        assert!(!tools[1].read_only);
        assert!(
            client.take_tools_changed(),
            "the list_changed notification must be noticed"
        );
        assert!(!client.take_tools_changed(), "the flag is consumed once");

        let result = client
            .call_tool("echo", json!({ "text": "hi" }))
            .await
            .expect("call");
        assert_eq!(protocol::result_to_text(&result), "ok");

        client.shutdown().await;
    }

    #[tokio::test]
    async fn reports_a_server_that_exits_before_answering() {
        let error = McpClient::connect(
            "dead",
            &dead_endpoint(),
            Path::new("."),
            Duration::from_secs(5),
        )
        .await
        .expect_err("must fail");
        assert!(error.contains("已退出"), "{error}");
    }
}
