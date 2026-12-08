//! MCP (Model Context Protocol) client for the Duckweed harness.
//!
//! Duckweed is the MCP *client*: servers are configured in
//! `~/.duckweed/mcp.json` (user) and `<workspace>/.duckweed/mcp.json`
//! (project), connected in the background when a session starts, and their
//! tools are exposed to the model as `mcp__<server>__<tool>`.
//!
//! Layout:
//! - `config`: the two `mcpServers` files, scopes and `${VAR}` expansion;
//! - `protocol`: JSON-RPC framing, tool listing and result rendering;
//! - `stdio` / `http`: the two supported transports;
//! - `client`: one connected server;
//! - `oauth`: OAuth 2.1 (discovery, dynamic client registration, PKCE,
//!   loopback callback, token storage and refresh) for remote servers;
//! - `hub`: every server of the session, its tools, resources, prompts and
//!   the management operations behind `/mcp`.
//!
//! Legacy HTTP+SSE remains out of scope; servers that only speak it are
//! reported as configuration errors.

mod client;
mod config;
mod http;
mod hub;
mod oauth;
mod protocol;
mod stdio;

use std::path::PathBuf;

pub use config::McpScope;
pub use hub::{McpEvent, McpHub, Status};
pub(crate) use protocol::{is_control_tool, is_tool_name};

/// Home directory used for the user-scope files.
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// A mock MCP server for the transport tests. Unix only: the helpers run the
/// server through bash.
#[cfg(all(test, unix))]
pub(crate) mod testing {
    use super::config::Endpoint;

    /// Answers the four requests duckweed makes, echoing the request id back.
    const MOCK_SERVER: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *notifications/initialized*) continue ;;
    *'"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-06-18","capabilities":{},"serverInfo":{"name":"mock","version":"1.0"},"instructions":"只在测试里使用"}}\n' "$id" ;;
    *'"tools/list"'*)
      printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","description":"回显","inputSchema":{"type":"object","properties":{"text":{"type":"string"}}},"annotations":{"readOnlyHint":true}},{"name":"boom","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"ok"}]}}\n' "$id" ;;
    *)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"unknown"}}\n' "$id" ;;
  esac
done
"#;

    /// stdio endpoint that runs [`MOCK_SERVER`] with bash.
    pub(crate) fn mock_endpoint() -> Endpoint {
        Endpoint::Stdio {
            command: "bash".to_string(),
            args: vec!["-c".to_string(), MOCK_SERVER.to_string()],
            env: Default::default(),
            cwd: None,
        }
    }

    /// stdio endpoint whose process exits before answering anything.
    pub(crate) fn dead_endpoint() -> Endpoint {
        Endpoint::Stdio {
            command: "bash".to_string(),
            args: vec!["-c".to_string(), "exit 0".to_string()],
            env: Default::default(),
            cwd: None,
        }
    }

    /// The `mcpServers` entry that runs [`MOCK_SERVER`].
    pub(crate) fn mock_entry() -> serde_json::Value {
        serde_json::json!({
            "type": "stdio",
            "command": "bash",
            "args": ["-c", MOCK_SERVER]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognises_mcp_tool_names() {
        assert!(is_tool_name("mcp__ha__HassTurnOn"));
        assert!(!is_tool_name("bash"));
    }
}
