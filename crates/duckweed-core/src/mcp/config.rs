//! MCP server configuration: two `mcpServers` files, scopes and `${VAR}` expansion.
//!
//! The on-disk shape matches the other MCP clients — a top-level `mcpServers`
//! object whose entries carry either `command`/`args`/`env`/`cwd` (stdio) or
//! `url`/`headers` (Streamable HTTP) — so a config can be copied from Claude
//! Code or pi without conversion. Unknown fields survive a rewrite: every
//! mutation goes through the parsed [`Value`], never through a re-serialised
//! struct.
//!
//! Two scopes exist: `~/.duckweed/mcp.json` (user) and
//! `<workspace>/.duckweed/mcp.json` (project). A project entry replaces a user
//! entry of the same name as a whole; fields are never merged, so a repository
//! cannot quietly reuse the credentials of the user's entry.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// Where a server entry is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpScope {
    /// `<workspace>/.duckweed/mcp.json` — travels with the project.
    Project,
    /// `~/.duckweed/mcp.json` — available in every project.
    User,
    /// Contributed by a plugin manifest; never written back to disk.
    Plugin,
}

impl McpScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::Project => "项目",
            Self::User => "全局",
            Self::Plugin => "插件",
        }
    }

    /// Parse `project` / `user` and the `-p` / `-g` flags used by `/mcp add`.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "project" | "local" | "-p" | "--project" | "项目" => Some(Self::Project),
            "user" | "global" | "-g" | "--global" | "全局" => Some(Self::User),
            _ => None,
        }
    }

    pub(crate) fn path(self, workspace: &Path, home: &Path) -> PathBuf {
        match self {
            Self::Project => workspace.join(".duckweed").join("mcp.json"),
            Self::User => home.join(".duckweed").join("mcp.json"),
            Self::Plugin => PathBuf::from("<插件>"),
        }
    }

    /// Whether entries of this scope live in a file the UI may rewrite.
    pub(crate) fn writable(self) -> bool {
        !matches!(self, Self::Plugin)
    }
}

/// How to reach one server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Endpoint {
    /// A child process speaking newline-delimited JSON-RPC on stdio.
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
    /// A Streamable HTTP endpoint (one POST per JSON-RPC message).
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// The entry could not be understood; the reason is shown in `/mcp`.
    Invalid(String),
}

/// One configured server.
#[derive(Clone, Debug)]
pub(crate) struct ServerConfig {
    pub name: String,
    pub scope: McpScope,
    pub endpoint: Endpoint,
    pub enabled: bool,
    /// Per-server request timeout in seconds; `None` uses the default.
    pub timeout_secs: Option<u64>,
    pub description: Option<String>,
    /// Forced MCP protocol revision; `None` negotiates via `initialize`.
    pub protocol: Option<String>,
    /// Raw `"oauth": {...}` object of an HTTP entry, parsed at connect time.
    pub oauth: Option<Value>,
    /// Original JSON entry, kept so unknown fields survive a rewrite.
    pub raw: Value,
}

impl ServerConfig {
    /// One-line description of the endpoint, safe to show in the UI.
    pub(crate) fn target(&self) -> String {
        match &self.endpoint {
            Endpoint::Stdio { command, args, .. } => {
                let mut line = command.clone();
                for arg in args {
                    line.push(' ');
                    line.push_str(arg);
                }
                line
            }
            Endpoint::Http { url, .. } => redact_url(url),
            Endpoint::Invalid(reason) => reason.clone(),
        }
    }
}

/// Read both file scopes; a project entry shadows a user entry of the same name.
#[cfg(test)]
pub(crate) fn load(workspace: &Path, home: &Path) -> Vec<ServerConfig> {
    load_scoped(workspace, home, true, Vec::new())
}

/// Read the configuration, optionally skipping the project scope (an untrusted
/// project must not start servers) and adding plugin-contributed servers.
///
/// Precedence: user < project < a file entry over a plugin entry of the same
/// name (a repository's own configuration is more specific than a bundle).
pub(crate) fn load_scoped(
    workspace: &Path,
    home: &Path,
    include_project: bool,
    plugin_servers: Vec<(String, Value)>,
) -> Vec<ServerConfig> {
    let mut merged: BTreeMap<String, ServerConfig> = BTreeMap::new();
    for (name, entry) in plugin_servers {
        merged.insert(name.clone(), parse_entry(&name, &entry, McpScope::Plugin));
    }
    let mut scopes = vec![McpScope::User];
    if include_project {
        scopes.push(McpScope::Project);
    }
    for scope in scopes {
        for (name, entry) in servers_in(&scope.path(workspace, home)) {
            merged.insert(name.clone(), parse_entry(&name, &entry, scope));
        }
    }
    merged.into_values().collect()
}

/// Add one entry; refuses to overwrite an existing server of the same scope.
pub(crate) fn add_entry(
    scope: McpScope,
    workspace: &Path,
    home: &Path,
    name: &str,
    entry: Value,
) -> Result<(), String> {
    let path = scope.path(workspace, home);
    let mut document = read_document(&path);
    let servers = servers_mut(&mut document, &path)?;
    if servers.contains_key(name) {
        return Err(format!(
            "{} 里已经有服务器 {name}，请先 /mcp remove {name}",
            path.display()
        ));
    }
    servers.insert(name.to_string(), entry);
    write_document(&path, &document, scope)
}

/// Delete one entry; `Ok(false)` means the scope file does not have it.
pub(crate) fn remove_entry(
    scope: McpScope,
    workspace: &Path,
    home: &Path,
    name: &str,
) -> Result<bool, String> {
    let path = scope.path(workspace, home);
    if !path.is_file() {
        return Ok(false);
    }
    let mut document = read_document(&path);
    let servers = servers_mut(&mut document, &path)?;
    if servers.remove(name).is_none() {
        return Ok(false);
    }
    write_document(&path, &document, scope)?;
    Ok(true)
}

/// Flip `enabled` on an existing entry, leaving every other field untouched.
pub(crate) fn set_enabled(
    scope: McpScope,
    workspace: &Path,
    home: &Path,
    name: &str,
    enabled: bool,
) -> Result<(), String> {
    let path = scope.path(workspace, home);
    let mut document = read_document(&path);
    let servers = servers_mut(&mut document, &path)?;
    let entry = servers
        .get_mut(name)
        .ok_or_else(|| format!("{} 里没有服务器 {name}", path.display()))?;
    let object = entry
        .as_object_mut()
        .ok_or_else(|| format!("服务器 {name} 的配置不是 JSON 对象"))?;
    if enabled {
        object.remove("enabled");
    } else {
        object.insert("enabled".to_string(), Value::Bool(false));
    }
    write_document(&path, &document, scope)
}

/// Parse one `mcpServers` entry.
pub(crate) fn parse_entry(name: &str, entry: &Value, scope: McpScope) -> ServerConfig {
    let enabled = entry
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let timeout_secs = entry
        .get("timeout")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0);
    let description = entry
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string);
    let protocol = entry
        .get("protocol")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && !text.eq_ignore_ascii_case("auto"))
        .map(str::to_string);
    ServerConfig {
        name: name.to_string(),
        scope,
        endpoint: parse_endpoint(entry),
        enabled,
        timeout_secs,
        description,
        protocol,
        oauth: entry
            .get("oauth")
            .filter(|value| value.is_object())
            .cloned(),
        raw: entry.clone(),
    }
}

fn parse_endpoint(entry: &Value) -> Endpoint {
    let declared = entry
        .get("type")
        .or_else(|| entry.get("transport"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase());
    let url = string_field(entry, "url");
    let command = string_field(entry, "command");
    let kind = match declared.as_deref() {
        Some("stdio") => Transport::Stdio,
        Some("http" | "streamable-http" | "streamable_http") => Transport::Http,
        Some("sse") => {
            return Endpoint::Invalid(
                "不支持 legacy HTTP+SSE 传输，请改用 Streamable HTTP（type: \"http\"）".to_string(),
            )
        }
        Some(other) => {
            return Endpoint::Invalid(format!("未知的 type：{other}（只支持 stdio / http）"))
        }
        // No explicit type: the fields decide, and an entry with neither is a
        // mistake rather than a silent stdio default.
        None => match (url.is_some(), command.is_some()) {
            (true, _) => Transport::Http,
            (false, true) => Transport::Stdio,
            (false, false) => return Endpoint::Invalid("缺少 url 或 command".to_string()),
        },
    };

    match kind {
        Transport::Stdio => {
            let Some(command) = command else {
                return Endpoint::Invalid("stdio 服务器缺少 command".to_string());
            };
            let args = entry
                .get("args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(expand_vars)
                        .collect()
                })
                .unwrap_or_default();
            let env = string_map(entry, "env");
            let cwd = string_field(entry, "cwd").map(|path| expand_home(&expand_vars(&path)));
            Endpoint::Stdio {
                command: expand_vars(&command),
                args,
                env,
                cwd,
            }
        }
        Transport::Http => {
            let Some(url) = url else {
                return Endpoint::Invalid("HTTP 服务器缺少 url".to_string());
            };
            let url = expand_vars(&url);
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Endpoint::Invalid(format!("url 必须是 http(s)：{url}"));
            }
            Endpoint::Http {
                url,
                headers: string_map(entry, "headers"),
            }
        }
    }
}

enum Transport {
    Stdio,
    Http,
}

fn string_field(entry: &Value, key: &str) -> Option<String> {
    entry
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Object of strings with `${VAR}` expansion. A value that expands to nothing
/// is dropped, so a missing credential variable cannot send an empty header.
fn string_map(entry: &Value, key: &str) -> BTreeMap<String, String> {
    entry
        .get(key)
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter_map(|(name, value)| {
                    let value = value.as_str()?;
                    let value = expand_vars(value);
                    (!value.is_empty()).then(|| (name.clone(), value))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Expand `${VAR}` and `${VAR:-default}` from the process environment.
pub(crate) fn expand_vars(raw: &str) -> String {
    expand_with(raw, |name| std::env::var(name).ok())
}

/// Same rules as [`expand_vars`] over an arbitrary source, which keeps the
/// expansion testable without touching the environment.
fn expand_with<F>(raw: &str, lookup: F) -> String
where
    F: Fn(&str) -> Option<String>,
{
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find('}') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let expression = &tail[..end];
        rest = &tail[end + 1..];
        match expression.split_once(":-") {
            Some((name, default)) => match lookup(name) {
                Some(value) if !value.is_empty() => out.push_str(&value),
                _ => out.push_str(default),
            },
            None => {
                if let Some(value) = lookup(expression) {
                    out.push_str(&value);
                }
            }
        }
    }
    out.push_str(rest);
    out
}

fn expand_home(path: &str) -> String {
    match path.strip_prefix("~/") {
        Some(rest) => match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home)
                .join(rest)
                .to_string_lossy()
                .into_owned(),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}

/// Drop the query string and fragment so a token in the URL never reaches the
/// UI or the logs.
pub(crate) fn redact_url(url: &str) -> String {
    let cut = url.find(['?', '#']).unwrap_or(url.len());
    url[..cut].to_string()
}

fn servers_in(path: &Path) -> Vec<(String, Value)> {
    let document = read_document(path);
    document
        .get("mcpServers")
        .and_then(Value::as_object)
        .map(|servers| {
            servers
                .iter()
                .map(|(name, entry)| (name.clone(), entry.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// A missing or unreadable file reads as an empty document; a broken file is
/// reported by the caller only when it has to be written.
fn read_document(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Map::new()))
}

fn servers_mut<'a>(
    document: &'a mut Value,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, String> {
    let root = document
        .as_object_mut()
        .ok_or_else(|| format!("{} 不是 JSON 对象", path.display()))?;
    let servers = root
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    servers
        .as_object_mut()
        .ok_or_else(|| format!("{} 的 mcpServers 不是对象", path.display()))
}

fn write_document(path: &Path, document: &Value, scope: McpScope) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
        // The user file may hold bearer tokens: keep it owner-only.
        if scope == McpScope::User {
            set_owner_only(parent, 0o700);
        }
    }
    let mut text = serde_json::to_string_pretty(document)
        .map_err(|error| format!("序列化配置失败：{error}"))?;
    text.push('\n');
    fs::write(path, text).map_err(|error| format!("写入 {} 失败：{error}", path.display()))?;
    if scope == McpScope::User {
        set_owner_only(path, 0o600);
    }
    Ok(())
}

#[cfg(unix)]
fn set_owner_only(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_owner_only(_path: &Path, _mode: u32) {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Temp {
        root: PathBuf,
    }

    impl Temp {
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "duckweed-mcp-config-{label}-{}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).expect("temp");
            Self { root }
        }

        fn workspace(&self) -> PathBuf {
            self.root.join("project")
        }

        fn home(&self) -> PathBuf {
            self.root.join("home")
        }

        fn write(&self, scope: McpScope, body: Value) {
            let path = scope.path(&self.workspace(), &self.home());
            fs::create_dir_all(path.parent().expect("parent")).expect("dir");
            fs::write(&path, serde_json::to_string_pretty(&body).expect("json")).expect("write");
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn expands_variables_and_defaults() {
        let expanded = expand_with("Bearer ${TOKEN}", |name| {
            (name == "TOKEN").then(|| "abc".to_string())
        });
        assert_eq!(expanded, "Bearer abc");
        assert_eq!(
            expand_with("${MISSING:-fallback}", |_| None),
            "fallback".to_string()
        );
        assert_eq!(expand_with("${MISSING}", |_| None), String::new());
        assert_eq!(
            expand_with("no ${ braces", |_| Some("x".to_string())),
            "no ${ braces".to_string()
        );
    }

    #[test]
    fn infers_transport_and_rejects_unsupported_ones() {
        let http = parse_entry(
            "ha",
            &json!({"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer x"}}),
            McpScope::User,
        );
        assert!(matches!(http.endpoint, Endpoint::Http { .. }));

        let stdio = parse_entry(
            "fs",
            &json!({"command": "npx", "args": ["-y", "server"]}),
            McpScope::User,
        );
        match stdio.endpoint {
            Endpoint::Stdio { command, args, .. } => {
                assert_eq!(command, "npx");
                assert_eq!(args, vec!["-y", "server"]);
            }
            other => panic!("expected stdio, got {other:?}"),
        }

        let sse = parse_entry(
            "old",
            &json!({"type": "sse", "url": "https://example.com/sse"}),
            McpScope::User,
        );
        assert!(matches!(sse.endpoint, Endpoint::Invalid(reason) if reason.contains("SSE")));

        let empty = parse_entry("nothing", &json!({}), McpScope::User);
        assert!(matches!(empty.endpoint, Endpoint::Invalid(_)));
    }

    #[test]
    fn project_entry_shadows_user_entry_as_a_whole() {
        let temp = Temp::new("shadow");
        temp.write(
            McpScope::User,
            json!({"mcpServers": {"ha": {"url": "https://user.example/mcp", "headers": {"A": "1"}}}}),
        );
        temp.write(
            McpScope::Project,
            json!({"mcpServers": {"ha": {"command": "server"}}}),
        );
        let servers = load(&temp.workspace(), &temp.home());
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0].scope, McpScope::Project);
        assert!(matches!(servers[0].endpoint, Endpoint::Stdio { .. }));
    }

    #[test]
    fn rewrites_keep_unknown_fields() {
        let temp = Temp::new("preserve");
        temp.write(
            McpScope::User,
            json!({"$schema": "https://example/mcp.schema.json",
                   "mcpServers": {"ha": {"url": "https://example.com/mcp", "custom": {"keep": true}}}}),
        );
        set_enabled(McpScope::User, &temp.workspace(), &temp.home(), "ha", false).expect("disable");
        let path = McpScope::User.path(&temp.workspace(), &temp.home());
        let text = fs::read_to_string(&path).expect("read");
        assert!(text.contains("\"$schema\""), "{text}");
        assert!(text.contains("\"keep\""), "{text}");
        assert!(text.contains("\"enabled\": false"), "{text}");

        set_enabled(McpScope::User, &temp.workspace(), &temp.home(), "ha", true).expect("enable");
        let text = fs::read_to_string(&path).expect("read");
        assert!(!text.contains("enabled"), "{text}");
    }

    #[test]
    fn add_refuses_duplicates_and_remove_reports_misses() {
        let temp = Temp::new("mutate");
        add_entry(
            McpScope::Project,
            &temp.workspace(),
            &temp.home(),
            "fs",
            json!({"command": "server"}),
        )
        .expect("add");
        let error = add_entry(
            McpScope::Project,
            &temp.workspace(),
            &temp.home(),
            "fs",
            json!({"command": "other"}),
        )
        .expect_err("duplicate must fail");
        assert!(error.contains("已经有服务器 fs"), "{error}");

        assert!(
            remove_entry(McpScope::Project, &temp.workspace(), &temp.home(), "fs").expect("remove")
        );
        assert!(
            !remove_entry(McpScope::Project, &temp.workspace(), &temp.home(), "fs")
                .expect("remove twice")
        );
        assert!(load(&temp.workspace(), &temp.home()).is_empty());
    }

    #[test]
    fn redacts_url_query_and_fragment() {
        assert_eq!(
            redact_url("https://example.com/mcp?token=secret#frag"),
            "https://example.com/mcp"
        );
        assert_eq!(
            redact_url("https://example.com/mcp"),
            "https://example.com/mcp"
        );
    }

    #[cfg(unix)]
    #[test]
    fn user_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let temp = Temp::new("perms");
        add_entry(
            McpScope::User,
            &temp.workspace(),
            &temp.home(),
            "ha",
            json!({"url": "https://example.com/mcp"}),
        )
        .expect("add");
        let path = McpScope::User.path(&temp.workspace(), &temp.home());
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
