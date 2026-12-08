//! MCP wire types: JSON-RPC 2.0 framing, tool listing and result rendering.
//!
//! Only the client side of the protocol is implemented, and only what a
//! tool-calling agent needs: `initialize`, `notifications/initialized`,
//! `tools/list` and `tools/call`. Server-initiated requests are answered with
//! "method not found" rather than ignored, so a server waiting on one does not
//! hang.

use serde_json::{json, Map, Value};

/// Protocol revision we announce. Servers answer with their own; anything they
/// return is accepted, because the tools surface has been stable across every
/// published revision.
pub(crate) const PROTOCOL_VERSION: &str = "2025-06-18";

/// Longest tool name the model providers accept.
pub(crate) const MAX_TOOL_NAME: usize = 64;
/// Longest tool description kept for the model.
const MAX_DESCRIPTION_CHARS: usize = 4_096;
/// Prefix every exposed MCP tool name carries.
pub(crate) const TOOL_PREFIX: &str = "mcp__";

/// Whether a tool call name belongs to an MCP server.
pub(crate) fn is_tool_name(name: &str) -> bool {
    name.starts_with(TOOL_PREFIX)
}

/// A JSON-RPC error object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "JSON-RPC 错误 {}：{}",
            self.code,
            clip(&self.message, 300)
        )
    }
}

/// One decoded incoming message.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Incoming {
    /// Answer to one of our requests.
    Response {
        id: u64,
        outcome: Result<Value, RpcError>,
    },
    /// The server asks us something; we only ever decline.
    ServerRequest { id: Value, method: String },
    /// Fire-and-forget message from the server.
    Notification { method: String },
    /// Anything we do not need to act on.
    Other,
}

/// A tool advertised by one server.
#[derive(Clone, Debug, PartialEq)]
pub struct McpTool {
    pub server: String,
    /// Name as the server knows it.
    pub name: String,
    /// Name exposed to the model: `mcp__<server>__<tool>`.
    pub exposed: String,
    pub description: String,
    pub schema: Value,
    /// `annotations.readOnlyHint`: the server claims the call changes nothing.
    pub read_only: bool,
}

/// Tools that expose MCP resources to the model. The names follow the
/// convention Pi, Codex and OpenCode use, so prompts written for them work.
pub(crate) const CONTROL_TOOLS: &[&str] = &[
    "list_mcp_resources",
    "list_mcp_resource_templates",
    "read_mcp_resource",
];

/// Whether a tool call is one of the resource control tools.
pub(crate) fn is_control_tool(name: &str) -> bool {
    CONTROL_TOOLS.contains(&name)
}

/// One resource advertised by a server.
#[derive(Clone, Debug, PartialEq)]
pub struct McpResource {
    pub server: String,
    pub uri: String,
    pub name: String,
    pub description: String,
    pub mime_type: Option<String>,
}

/// One resource URI template.
#[derive(Clone, Debug, PartialEq)]
pub struct ResourceTemplate {
    pub server: String,
    pub uri_template: String,
    pub name: String,
    pub description: String,
}

/// One argument of a prompt template.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptArgument {
    pub name: String,
    pub description: String,
    pub required: bool,
}

/// One user-invoked prompt template.
#[derive(Clone, Debug, PartialEq)]
pub struct McpPrompt {
    pub server: String,
    pub name: String,
    pub description: String,
    pub arguments: Vec<PromptArgument>,
}

/// Which optional surfaces the server declared in `initialize`.
pub(crate) fn capabilities(result: &Value) -> (bool, bool) {
    let Some(capabilities) = result.get("capabilities").and_then(Value::as_object) else {
        return (false, false);
    };
    (
        capabilities.contains_key("resources"),
        capabilities.contains_key("prompts"),
    )
}

/// Read a `resources/list` result: the resources plus the next cursor.
pub(crate) fn parse_resources(server: &str, result: &Value) -> (Vec<McpResource>, Option<String>) {
    let resources = result
        .get("resources")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let uri = item.get("uri").and_then(Value::as_str)?.trim();
                    if uri.is_empty() {
                        return None;
                    }
                    Some(McpResource {
                        server: server.to_string(),
                        uri: uri.to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(uri)
                            .to_string(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        mime_type: item
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (resources, next_cursor(result))
}

/// Read a `resources/templates/list` result.
pub(crate) fn parse_resource_templates(
    server: &str,
    result: &Value,
) -> (Vec<ResourceTemplate>, Option<String>) {
    let templates = result
        .get("resourceTemplates")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let uri_template = item.get("uriTemplate").and_then(Value::as_str)?.trim();
                    if uri_template.is_empty() {
                        return None;
                    }
                    Some(ResourceTemplate {
                        server: server.to_string(),
                        uri_template: uri_template.to_string(),
                        name: item
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or(uri_template)
                            .to_string(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (templates, next_cursor(result))
}

/// Read a `prompts/list` result.
pub(crate) fn parse_prompts(server: &str, result: &Value) -> (Vec<McpPrompt>, Option<String>) {
    let prompts = result
        .get("prompts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name").and_then(Value::as_str)?.trim();
                    if name.is_empty() {
                        return None;
                    }
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_array)
                        .map(|arguments| {
                            arguments
                                .iter()
                                .filter_map(|argument| {
                                    Some(PromptArgument {
                                        name: argument
                                            .get("name")
                                            .and_then(Value::as_str)?
                                            .to_string(),
                                        description: argument
                                            .get("description")
                                            .and_then(Value::as_str)
                                            .unwrap_or_default()
                                            .to_string(),
                                        required: argument
                                            .get("required")
                                            .and_then(Value::as_bool)
                                            .unwrap_or(false),
                                    })
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    Some(McpPrompt {
                        server: server.to_string(),
                        name: name.to_string(),
                        description: item
                            .get("description")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    (prompts, next_cursor(result))
}

fn next_cursor(result: &Value) -> Option<String> {
    result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string)
}

/// Render a `resources/read` result for the model.
pub(crate) fn resource_contents_to_text(result: &Value) -> String {
    let Some(contents) = result.get("contents").and_then(Value::as_array) else {
        return result.to_string();
    };
    let mut parts = Vec::new();
    for item in contents {
        let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
        let mime = item.get("mimeType").and_then(Value::as_str).unwrap_or("");
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            parts.push(format!(
                "[资源 {uri} {mime}]
{text}"
            ));
        } else if let Some(blob) = item.get("blob").and_then(Value::as_str) {
            parts.push(format!(
                "[二进制资源 {uri} {mime}，{} 字节 base64，未放入上下文]",
                blob.len()
            ));
        } else {
            parts.push(format!("[资源 {uri} {mime}]（没有可显示内容）"));
        }
    }
    if parts.is_empty() {
        "（服务器没有返回资源内容）".to_string()
    } else {
        parts.join("\n\n")
    }
}

/// Render a `prompts/get` result (role: content) for the user message.
pub(crate) fn prompt_result_to_text(result: &Value) -> String {
    let mut out = String::new();
    if let Some(description) = result.get("description").and_then(Value::as_str) {
        if !description.trim().is_empty() {
            out.push_str(description.trim());
            out.push_str("\n\n");
        }
    }
    let Some(messages) = result.get("messages").and_then(Value::as_array) else {
        if out.is_empty() {
            return result.to_string();
        }
        return out.trim_end().to_string();
    };
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        let content = message.get("content").unwrap_or(&Value::Null);
        let text = match content.get("type").and_then(Value::as_str) {
            Some("text") => content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            Some("image") | Some("audio") => "[非文本内容已省略]".to_string(),
            Some("resource") => content
                .get("resource")
                .map(resource_summary)
                .unwrap_or_else(|| "[资源]".to_string()),
            _ => content.to_string(),
        };
        out.push_str(&format!("[{role}]\n{text}\n\n"));
    }
    out.trim_end().to_string()
}

fn resource_summary(resource: &Value) -> String {
    let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
    match resource.get("text").and_then(Value::as_str) {
        Some(text) => format!("[资源 {uri}]\n{text}"),
        None => format!("[二进制资源 {uri}]"),
    }
}

/// Build a JSON-RPC request.
pub(crate) fn request(id: u64, method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// Build a JSON-RPC notification (no id, no answer expected).
pub(crate) fn notification(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}

/// Build the "method not found" answer to a server request.
pub(crate) fn method_not_found(id: &Value, method: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": -32601,
            "message": format!("duckweed 客户端不支持 {method}")
        }
    })
}

/// Parameters of the opening handshake.
///
/// No client capabilities are declared on purpose: without `roots`,
/// `sampling` or `elicitation` a server has no reason to call back into us.
pub(crate) fn initialize_params() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "capabilities": {},
        "clientInfo": {
            "name": "duckweed",
            "version": env!("CARGO_PKG_VERSION")
        }
    })
}

/// Sort one decoded JSON value into the message kinds we handle.
pub(crate) fn classify(message: &Value) -> Incoming {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id");
    match (method, id) {
        (Some(method), Some(id)) if !id.is_null() => Incoming::ServerRequest {
            id: id.clone(),
            method: method.to_string(),
        },
        (Some(method), _) => Incoming::Notification {
            method: method.to_string(),
        },
        (None, Some(id)) => {
            let Some(id) = id.as_u64() else {
                return Incoming::Other;
            };
            if let Some(error) = message.get("error") {
                let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                let text = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("服务器没有给出原因")
                    .to_string();
                return Incoming::Response {
                    id,
                    outcome: Err(RpcError {
                        code,
                        message: text,
                    }),
                };
            }
            Incoming::Response {
                id,
                outcome: Ok(message.get("result").cloned().unwrap_or(Value::Null)),
            }
        }
        _ => Incoming::Other,
    }
}

/// Read a `tools/list` result: the tools plus the cursor of the next page.
pub(crate) fn parse_tools(server: &str, result: &Value) -> (Vec<McpTool>, Option<String>) {
    let tools = result
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| parse_tool(server, item))
                .collect()
        })
        .unwrap_or_default();
    let cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .filter(|cursor| !cursor.is_empty())
        .map(str::to_string);
    (tools, cursor)
}

fn parse_tool(server: &str, item: &Value) -> Option<McpTool> {
    let name = item.get("name").and_then(Value::as_str)?.trim();
    if name.is_empty() {
        return None;
    }
    let description = clip(
        item.get("description")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        MAX_DESCRIPTION_CHARS,
    );
    let read_only = item
        .get("annotations")
        .and_then(|annotations| annotations.get("readOnlyHint"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(McpTool {
        server: server.to_string(),
        name: name.to_string(),
        exposed: tool_name(server, name),
        description,
        schema: normalize_schema(item.get("inputSchema")),
        read_only,
    })
}

/// Exposed name for one server tool: `mcp__<server>__<tool>`.
///
/// Characters outside `[A-Za-z0-9_-]` become `_`, and a name longer than the
/// provider limit keeps a readable prefix plus a short digest of the full name,
/// so two long tools cannot collapse onto the same exposed name.
pub(crate) fn tool_name(server: &str, tool: &str) -> String {
    let full = format!("{TOOL_PREFIX}{}__{}", sanitize(server), sanitize(tool));
    if full.len() <= MAX_TOOL_NAME {
        return full;
    }
    let keep = MAX_TOOL_NAME - 9;
    format!("{}_{:08x}", &full[..keep], digest(&full))
}

pub(crate) fn sanitize(raw: &str) -> String {
    raw.chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// FNV-1a: only needs to be stable inside one process, because the hub keeps a
/// table from exposed name back to the server's own tool name.
fn digest(text: &str) -> u32 {
    text.bytes().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    })
}

/// Force the shape every provider accepts: an object schema with `properties`.
///
/// Unknown keywords are passed through untouched, so `additionalProperties`,
/// `required` and friends keep working.
pub(crate) fn normalize_schema(schema: Option<&Value>) -> Value {
    let mut object = match schema {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if object.get("type").and_then(Value::as_str) != Some("object") {
        object.insert("type".to_string(), Value::String("object".to_string()));
    }
    if !object.get("properties").is_some_and(Value::is_object) {
        object.insert("properties".to_string(), Value::Object(Map::new()));
    }
    Value::Object(object)
}

/// Render a `tools/call` result as the text handed back to the model.
///
/// Text is passed through, images and binary resources are summarised instead
/// of dumped into the context, and `isError` results are labelled so the model
/// does not read a failure as data.
pub(crate) fn result_to_text(result: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(content) = result.get("content").and_then(Value::as_array) {
        for item in content {
            parts.push(content_to_text(item));
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            parts.push(structured.to_string());
        }
    }
    let mut text = parts
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        text = "（服务器没有返回内容）".to_string();
    }
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        text = format!("工具返回错误：\n{text}");
    }
    text
}

fn content_to_text(item: &Value) -> String {
    match item.get("type").and_then(Value::as_str) {
        Some("text") => item
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Some("image") | Some("audio") => {
            let kind = if item.get("type").and_then(Value::as_str) == Some("image") {
                "图片"
            } else {
                "音频"
            };
            let mime = item
                .get("mimeType")
                .and_then(Value::as_str)
                .unwrap_or("未知类型");
            let bytes = item
                .get("data")
                .and_then(Value::as_str)
                .map(str::len)
                .unwrap_or(0);
            format!("[{kind} {mime}，{bytes} 字节 base64，未放入上下文]")
        }
        Some("resource") => {
            let resource = item.get("resource").unwrap_or(item);
            let uri = resource.get("uri").and_then(Value::as_str).unwrap_or("");
            match resource.get("text").and_then(Value::as_str) {
                Some(text) => format!("[资源 {uri}]\n{text}"),
                None => {
                    let mime = resource
                        .get("mimeType")
                        .and_then(Value::as_str)
                        .unwrap_or("未知类型");
                    let bytes = resource
                        .get("blob")
                        .and_then(Value::as_str)
                        .map(str::len)
                        .unwrap_or(0);
                    format!("[二进制资源 {uri} {mime}，{bytes} 字节 base64，未放入上下文]")
                }
            }
        }
        Some("resource_link") => {
            let uri = item.get("uri").and_then(Value::as_str).unwrap_or("");
            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
            format!("[资源链接 {name} {uri}]")
        }
        // An unknown content type is kept verbatim rather than dropped, so a
        // newer server does not look like it returned nothing.
        _ => item.to_string(),
    }
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("…（已截断）");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_sanitized_and_bounded() {
        assert_eq!(tool_name("ha", "HassTurnOn"), "mcp__ha__HassTurnOn");
        assert_eq!(
            tool_name("home assistant", "light.set"),
            "mcp__home_assistant__light_set"
        );
        let long = tool_name("server", &"x".repeat(200));
        assert!(long.len() <= MAX_TOOL_NAME, "{}", long.len());
        assert!(long.starts_with("mcp__server__"));
        // Two different long names must not collide after truncation.
        let other = tool_name("server", &format!("{}y", "x".repeat(200)));
        assert_ne!(long, other);
    }

    #[test]
    fn schema_is_forced_to_an_object_with_properties() {
        let schema = normalize_schema(None);
        assert_eq!(schema["type"], "object");
        assert!(schema["properties"].is_object());

        let kept = normalize_schema(Some(&json!({
            "type": "string",
            "required": ["path"],
            "additionalProperties": false
        })));
        assert_eq!(kept["type"], "object");
        assert_eq!(kept["required"][0], "path");
        assert_eq!(kept["additionalProperties"], false);
    }

    #[test]
    fn parses_tools_with_annotations_and_cursor() {
        let (tools, cursor) = parse_tools(
            "ha",
            &json!({
                "tools": [
                    {"name": "HassTurnOn", "description": "开灯",
                     "inputSchema": {"properties": {"entity_id": {"type": "string"}}},
                     "annotations": {"readOnlyHint": false}},
                    {"name": "GetLiveContext", "annotations": {"readOnlyHint": true}},
                    {"description": "没有名字的工具会被跳过"}
                ],
                "nextCursor": "page2"
            }),
        );
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].exposed, "mcp__ha__HassTurnOn");
        assert!(!tools[0].read_only);
        assert!(tools[1].read_only);
        assert_eq!(cursor.as_deref(), Some("page2"));
    }

    #[test]
    fn classifies_incoming_messages() {
        let response = classify(&json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}));
        assert_eq!(
            response,
            Incoming::Response {
                id: 7,
                outcome: Ok(json!({"ok": true}))
            }
        );

        let failure = classify(
            &json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -32602, "message": "bad"}}),
        );
        match failure {
            Incoming::Response { id, outcome } => {
                assert_eq!(id, 8);
                assert_eq!(
                    outcome.expect_err("error"),
                    RpcError {
                        code: -32602,
                        message: "bad".to_string()
                    }
                );
            }
            other => panic!("expected response, got {other:?}"),
        }

        assert_eq!(
            classify(&json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})),
            Incoming::Notification {
                method: "notifications/tools/list_changed".to_string()
            }
        );
        assert!(matches!(
            classify(&json!({"jsonrpc": "2.0", "id": 1, "method": "roots/list"})),
            Incoming::ServerRequest { .. }
        ));
        assert_eq!(classify(&json!({"nonsense": true})), Incoming::Other);
    }

    #[test]
    fn renders_results_without_dumping_binary() {
        let text = result_to_text(&json!({
            "content": [
                {"type": "text", "text": "第一段"},
                {"type": "image", "mimeType": "image/png", "data": "AAAA"},
                {"type": "resource", "resource": {"uri": "file://a.txt", "text": "内容"}},
                {"type": "resource_link", "name": "日志", "uri": "file://log"}
            ]
        }));
        assert!(text.contains("第一段"));
        assert!(text.contains("[图片 image/png，4 字节 base64，未放入上下文]"));
        assert!(text.contains("[资源 file://a.txt]"));
        assert!(text.contains("[资源链接 日志 file://log]"));
        assert!(!text.contains("AAAA"));

        let failure = result_to_text(
            &json!({"content": [{"type": "text", "text": "炸了"}], "isError": true}),
        );
        assert!(failure.starts_with("工具返回错误："), "{failure}");

        assert_eq!(result_to_text(&json!({})), "（服务器没有返回内容）");
        assert_eq!(
            result_to_text(&json!({"structuredContent": {"a": 1}})),
            "{\"a\":1}"
        );
    }

    #[test]
    fn parses_resources_templates_and_prompts() {
        let (resources, cursor) = parse_resources(
            "fs",
            &json!({
                "resources": [
                    {"uri": "file://a.txt", "name": "a", "mimeType": "text/plain"},
                    {"name": "没有 uri"}
                ],
                "nextCursor": "next"
            }),
        );
        assert_eq!(resources.len(), 1);
        assert_eq!(resources[0].server, "fs");
        assert_eq!(cursor.as_deref(), Some("next"));

        let (templates, _) = parse_resource_templates(
            "fs",
            &json!({"resourceTemplates": [{"uriTemplate": "file://{path}", "name": "文件"}]}),
        );
        assert_eq!(templates.len(), 1);
        assert_eq!(templates[0].uri_template, "file://{path}");

        let (prompts, _) = parse_prompts(
            "gh",
            &json!({"prompts": [
                {"name": "review", "description": "审查", "arguments": [
                    {"name": "path", "required": true}
                ]},
                {"description": "没有名字"}
            ]}),
        );
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].arguments[0].name, "path");
        assert!(prompts[0].arguments[0].required);
    }

    #[test]
    fn renders_resource_and_prompt_results() {
        let text = resource_contents_to_text(&json!({
            "contents": [
                {"uri": "file://a.txt", "mimeType": "text/plain", "text": "内容"},
                {"uri": "file://b.bin", "mimeType": "application/octet-stream", "blob": "AAAA"}
            ]
        }));
        assert!(text.contains("[资源 file://a.txt text/plain]"), "{text}");
        assert!(text.contains("内容"), "{text}");
        assert!(text.contains("二进制资源 file://b.bin"), "{text}");
        assert!(!text.contains("AAAA"), "{text}");

        let prompt = prompt_result_to_text(&json!({
            "description": "审查提示",
            "messages": [
                {"role": "user", "content": {"type": "text", "text": "请审查"}},
                {"role": "assistant", "content": {"type": "text", "text": "好的"}}
            ]
        }));
        assert!(prompt.contains("审查提示"), "{prompt}");
        assert!(prompt.contains("[user]\n请审查"), "{prompt}");
        assert!(prompt.contains("[assistant]\n好的"), "{prompt}");
    }

    #[test]
    fn reads_capabilities() {
        assert_eq!(
            capabilities(&json!({"capabilities": {"resources": {}, "prompts": {}}})),
            (true, true)
        );
        assert_eq!(capabilities(&json!({"capabilities": {}})), (false, false));
        assert_eq!(capabilities(&json!({})), (false, false));
    }
}
