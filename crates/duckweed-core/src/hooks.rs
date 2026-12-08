//! Lifecycle hooks: shell commands that run at fixed points of a session.
//!
//! The configuration format follows the subset of Claude Code's hooks that this
//! harness can honour, so a hook script can be copied over with little work:
//!
//! ```json
//! {
//!   "hooks": {
//!     "PreToolUse": [
//!       {
//!         "matcher": "bash|write",
//!         "hooks": [
//!           { "type": "command", "command": "./scripts/check.sh", "timeout": 10 }
//!         ]
//!       }
//!     ],
//!     "SessionStart": [ { "hooks": [ { "command": "echo '注意：本机仅用于授权测试'" } ] } ]
//!   }
//! }
//! ```
//!
//! Files: `~/.duckweed/hooks.json` (user) and `<workspace>/.duckweed/hooks.json`
//! (project; only read for a trusted project). Plugins may contribute more
//! groups through [`Hooks::merge`](Hooks).
//!
//! Contract for a command hook:
//! - the event payload arrives as a JSON object on stdin;
//! - environment: `DUCKWEED_HOOK_EVENT`, `DUCKWEED_PROJECT_DIR`, and
//!   `DUCKWEED_TOOL_NAME` for tool events;
//! - **exit code 2** blocks the action (the reason is stderr, falling back to
//!   stdout). `PreToolUse` denies the call, `UserPromptSubmit` rejects the
//!   prompt, `Stop` asks the agent to keep working;
//! - exit code 0 with a JSON object on stdout is interpreted: `decision:
//!   "block"` + `reason`, or `hookSpecificOutput.permissionDecision` and
//!   `hookSpecificOutput.additionalContext`;
//! - a timeout or any other exit code means "no opinion", never a block.
//!
//! Only synchronous `command` hooks are supported. HTTP, prompt, agent and
//! async hooks are reported as unsupported instead of silently ignored.

use std::path::{Path, PathBuf};
use std::time::Duration;

use harness_llm::ToolCall;
use serde_json::{json, Value};

/// Default per-handler timeout when the entry does not set one.
const DEFAULT_TIMEOUT_SECS: u64 = 10;
/// Upper bound for a configured timeout.
const MAX_TIMEOUT_SECS: u64 = 300;
/// Longest reason/context kept from one handler.
const MAX_TEXT_CHARS: usize = 4_000;
/// Longest stdout read from one handler, so a chatty script cannot stall us.
const MAX_STDOUT_BYTES: usize = 64 * 1024;

/// One lifecycle point.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookEvent {
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PostToolUseFailure,
    Stop,
    SubagentStart,
    SubagentStop,
}

impl HookEvent {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::PostToolUseFailure => "PostToolUseFailure",
            Self::Stop => "Stop",
            Self::SubagentStart => "SubagentStart",
            Self::SubagentStop => "SubagentStop",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        match name.trim() {
            "SessionStart" => Some(Self::SessionStart),
            "SessionEnd" => Some(Self::SessionEnd),
            "UserPromptSubmit" => Some(Self::UserPromptSubmit),
            "PreToolUse" => Some(Self::PreToolUse),
            "PostToolUse" => Some(Self::PostToolUse),
            "PostToolUseFailure" => Some(Self::PostToolUseFailure),
            "Stop" => Some(Self::Stop),
            "SubagentStart" => Some(Self::SubagentStart),
            "SubagentStop" => Some(Self::SubagentStop),
            _ => None,
        }
    }

    /// Events whose handler output can carry model-visible context.
    fn uses_context(self) -> bool {
        matches!(
            self,
            Self::SessionStart | Self::UserPromptSubmit | Self::PreToolUse | Self::PostToolUse
        )
    }
}

/// What the hook chain decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HookOutcome {
    /// Run the action; optional context is injected next to it.
    Continue { context: Option<String> },
    /// Do not run the action (or keep the turn going for `Stop`).
    Block { reason: String },
}

impl HookOutcome {
    pub(crate) fn allow() -> Self {
        Self::Continue { context: None }
    }

    pub(crate) fn blocked(reason: impl Into<String>) -> Self {
        Self::Block {
            reason: reason.into(),
        }
    }

    pub(crate) fn is_blocked(&self) -> bool {
        matches!(self, Self::Block { .. })
    }

    pub(crate) fn context(&self) -> Option<&str> {
        match self {
            Self::Continue { context } => context.as_deref(),
            Self::Block { .. } => None,
        }
    }

    fn merge(&mut self, other: HookOutcome) {
        match (&mut *self, other) {
            (Self::Block { .. }, _) => {}
            (_, Self::Block { reason }) => *self = Self::Block { reason },
            (Self::Continue { context: mine }, Self::Continue { context: theirs }) => {
                if let Some(theirs) = theirs {
                    let joined = match mine.take() {
                        Some(mine) => format!("{mine}\n{theirs}"),
                        None => theirs,
                    };
                    *mine = Some(clip(&joined, MAX_TEXT_CHARS));
                }
            }
        }
    }
}

/// One command handler.
#[derive(Clone, Debug)]
struct Handler {
    command: String,
    timeout: Duration,
}

/// Handlers of one event, optionally filtered by a matcher.
#[derive(Clone, Debug)]
struct HookGroup {
    event: HookEvent,
    /// `None` matches everything.
    matcher: Option<String>,
    handlers: Vec<Handler>,
}

/// The loaded hook configuration of this session.
#[derive(Default)]
pub struct Hooks {
    groups: Vec<HookGroup>,
    workspace: PathBuf,
    warnings: Vec<String>,
}

impl std::fmt::Debug for Hooks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Hooks")
            .field("groups", &self.groups.len())
            .field("warnings", &self.warnings.len())
            .finish()
    }
}

impl Hooks {
    /// Empty set, used by tests before a session is configured.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self::default()
    }

    /// Read the user scope, the project scope (when trusted) and plugin groups.
    pub fn load(
        workspace: &Path,
        home: &Path,
        project_trusted: bool,
        plugin_groups: Vec<(String, Value)>,
    ) -> Self {
        let mut hooks = Self {
            workspace: workspace.to_path_buf(),
            ..Self::default()
        };
        let user = home.join(".duckweed").join("hooks.json");
        hooks.load_file(&user, "全局", true);
        if project_trusted {
            let project = workspace.join(".duckweed").join("hooks.json");
            hooks.load_file(&project, "项目", true);
        } else if workspace.join(".duckweed").join("hooks.json").is_file() {
            hooks.warnings.push(
                "项目未受信任，已跳过 .duckweed/hooks.json（用 /trust 信任项目后重载）".to_string(),
            );
        }
        for (source, value) in plugin_groups {
            hooks.parse_document(&format!("插件 {source}"), &value);
        }
        hooks
    }

    fn load_file(&mut self, path: &Path, label: &str, _report_missing: bool) {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    self.warnings.push(format!(
                        "读取 {label} Hooks 配置 {} 失败：{error}",
                        path.display()
                    ));
                }
                return;
            }
        };
        if text.len() > 1024 * 1024 {
            self.warnings.push(format!(
                "{label} Hooks 配置超过 1MB，已忽略：{}",
                path.display()
            ));
            return;
        }
        match serde_json::from_str::<Value>(&text) {
            Ok(value) => self.parse_document(label, &value),
            Err(error) => self.warnings.push(format!(
                "{label} Hooks 配置 {} 不是合法 JSON：{error}",
                path.display()
            )),
        }
    }

    fn parse_document(&mut self, source: &str, value: &Value) {
        let Some(map) = value.get("hooks").and_then(Value::as_object) else {
            self.warnings
                .push(format!("{source} 的 Hooks 配置缺少 hooks 对象"));
            return;
        };
        for (event_name, groups) in map {
            let Some(event) = HookEvent::parse(event_name) else {
                self.warnings
                    .push(format!("{source}：不支持的事件 {event_name}，已跳过"));
                continue;
            };
            let Some(groups) = groups.as_array() else {
                self.warnings
                    .push(format!("{source}：{event_name} 的值必须是数组"));
                continue;
            };
            for (index, group) in groups.iter().enumerate() {
                match parse_group(event, group) {
                    Ok(Some(group)) => self.groups.push(group),
                    Ok(None) => {}
                    Err(error) => self
                        .warnings
                        .push(format!("{source}：{event_name}[{index}] {error}")),
                }
            }
        }
    }

    /// Whether no handler is configured at all.
    ///
    /// Front-ends use this to skip the async round trip for a session that has
    /// no hooks: there is nothing to wait for, so the prompt can be committed
    /// on the calling thread.
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Human-readable state for `/hooks`.
    /// One row per configured event, for the `/hooks` panel.
    pub fn event_rows(&self) -> Vec<(String, usize)> {
        use std::collections::BTreeMap;
        let mut per_event: BTreeMap<String, usize> = BTreeMap::new();
        for group in &self.groups {
            *per_event
                .entry(group.event.as_str().to_string())
                .or_default() += group.handlers.len();
        }
        per_event.into_iter().collect()
    }

    pub fn summary(&self) -> String {
        let mut out = String::new();
        if self.groups.is_empty() {
            out.push_str("没有配置生命周期 Hooks。\n");
        } else {
            use std::collections::BTreeMap;
            let mut per_event: BTreeMap<&str, usize> = BTreeMap::new();
            for group in &self.groups {
                *per_event.entry(group.event.as_str()).or_default() += group.handlers.len();
            }
            out.push_str(&format!(
                "已加载 {} 个 Hook 处理器：\n",
                per_event.values().sum::<usize>()
            ));
            for (event, count) in per_event {
                out.push_str(&format!("  {event}：{count} 个\n"));
            }
        }
        out.push_str(
            "\n配置文件：~/.duckweed/hooks.json（全局）、<工作区>/.duckweed/hooks.json（项目，需信任）。\n\
             支持事件：SessionStart、SessionEnd、UserPromptSubmit、PreToolUse、PostToolUse、\
             PostToolUseFailure、Stop、SubagentStart、SubagentStop。\n\
             处理器：{\"type\":\"command\",\"command\":\"...\",\"timeout\":10}；\
             stdin 收到事件 JSON，exit 2 阻止动作（stderr 为原因），\
             exit 0 + JSON 可返回 decision/permissionDecision/additionalContext。\n\
             目前只支持同步 command 处理器（HTTP / prompt / agent / async 会被跳过并告警）。",
        );
        for warning in &self.warnings {
            out.push_str(&format!("\n⚠️ {warning}"));
        }
        out.push_str("\n用 /hooks reload 重新读取配置。");
        out
    }

    /// Command line of one dumped configuration, used by tests.
    #[cfg(test)]
    pub(crate) fn dump(&self) -> String {
        let mut lines = Vec::new();
        for group in &self.groups {
            let matcher = group.matcher.as_deref().unwrap_or("*");
            for handler in &group.handlers {
                lines.push(format!(
                    "{}[{}] {} ({}s)",
                    group.event.as_str(),
                    matcher,
                    handler.command,
                    handler.timeout.as_secs()
                ));
            }
        }
        lines.join("\n")
    }

    /// Run the `PreToolUse` chain for one call.
    pub(crate) async fn pre_tool_use(&self, call: &ToolCall, agent: Option<&str>) -> HookOutcome {
        let payload = json!({
            "hook_event_name": HookEvent::PreToolUse.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "tool_name": call.name,
            "tool_input": parse_arguments(&call.arguments),
            "agent": agent,
        });
        let mut outcome = HookOutcome::allow();
        for result in self
            .run(HookEvent::PreToolUse, matcher_text(call, agent), payload)
            .await
        {
            merge_result(&mut outcome, result, true);
            if outcome.is_blocked() {
                break;
            }
        }
        outcome
    }

    /// Run the `PostToolUse`/`PostToolUseFailure` chain and return context to
    /// append to the tool result.
    pub(crate) async fn post_tool_use(
        &self,
        call: &ToolCall,
        output: &str,
        failed: bool,
        agent: Option<&str>,
    ) -> Option<String> {
        let event = if failed {
            HookEvent::PostToolUseFailure
        } else {
            HookEvent::PostToolUse
        };
        let payload = json!({
            "hook_event_name": event.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "tool_name": call.name,
            "tool_input": parse_arguments(&call.arguments),
            "tool_output": clip(output, MAX_TEXT_CHARS),
            "tool_failed": failed,
            "agent": agent,
        });
        let mut outcome = HookOutcome::allow();
        for result in self.run(event, matcher_text(call, agent), payload).await {
            merge_result(&mut outcome, result, event.uses_context());
        }
        match outcome {
            HookOutcome::Continue { context } => context,
            HookOutcome::Block { reason } => Some(format!("【钩子反馈】{reason}")),
        }
    }

    /// Run `UserPromptSubmit`; a block means the prompt must not be sent.
    pub async fn user_prompt_submit(&self, prompt: &str) -> HookOutcome {
        let payload = json!({
            "hook_event_name": HookEvent::UserPromptSubmit.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "prompt": prompt,
        });
        let mut outcome = HookOutcome::allow();
        for result in self.run(HookEvent::UserPromptSubmit, None, payload).await {
            merge_result(&mut outcome, result, true);
            if outcome.is_blocked() {
                break;
            }
        }
        outcome
    }

    /// Run `Stop`; a block asks the agent to keep working with the given reason.
    pub(crate) async fn stop(&self, last_text: &str) -> HookOutcome {
        let payload = json!({
            "hook_event_name": HookEvent::Stop.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "last_assistant_message": clip(last_text, MAX_TEXT_CHARS),
        });
        let mut outcome = HookOutcome::allow();
        for result in self.run(HookEvent::Stop, None, payload).await {
            merge_result(&mut outcome, result, false);
            if outcome.is_blocked() {
                break;
            }
        }
        outcome
    }

    /// Run `SessionStart` and return context for the system prompt.
    pub async fn session_start(&self, source: &str) -> Option<String> {
        let payload = json!({
            "hook_event_name": HookEvent::SessionStart.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "source": source,
        });
        let mut outcome = HookOutcome::allow();
        for result in self.run(HookEvent::SessionStart, None, payload).await {
            merge_result(&mut outcome, result, true);
        }
        match outcome {
            HookOutcome::Continue { context } => context,
            HookOutcome::Block { reason } => Some(format!("【SessionStart 钩子】{reason}")),
        }
    }

    /// Fire an event nobody waits on (`SessionEnd`, `SubagentStart`, `SubagentStop`).
    pub async fn notify(
        &self,
        event: HookEvent,
        agent: Option<&str>,
        detail: Option<&str>,
    ) -> Option<String> {
        let payload = json!({
            "hook_event_name": event.as_str(),
            "session_id": session_id(),
            "cwd": self.workspace.to_string_lossy(),
            "agent": agent,
            "detail": detail,
        });
        let mut outcome = HookOutcome::allow();
        for result in self.run(event, agent.map(str::to_string), payload).await {
            merge_result(&mut outcome, result, event.uses_context());
        }
        outcome.context().map(str::to_string)
    }

    /// Run every matching handler, in configuration order.
    async fn run(
        &self,
        event: HookEvent,
        matcher_text: Option<String>,
        payload: Value,
    ) -> Vec<Value> {
        let matching: Vec<&Handler> = self
            .groups
            .iter()
            .filter(|group| group.event == event)
            .filter(|group| match (&group.matcher, &matcher_text) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(pattern), Some(text)) => matches_pattern(pattern, text),
            })
            .flat_map(|group| group.handlers.iter())
            .collect();
        if matching.is_empty() {
            return Vec::new();
        }
        let stdin = payload.to_string();
        let mut results = Vec::with_capacity(matching.len());
        for handler in matching {
            results.push(self.run_handler(handler, &stdin, event).await);
        }
        results
    }

    /// Run one command handler and turn its exit code/stdout into a verdict.
    async fn run_handler(&self, handler: &Handler, stdin: &str, event: HookEvent) -> Value {
        let mut command = shell_command(&handler.command);
        command
            .current_dir(self.workspace.clone())
            .env("DUCKWEED_HOOK_EVENT", event.as_str())
            .env(
                "DUCKWEED_PROJECT_DIR",
                self.workspace.to_string_lossy().to_string(),
            )
            .env(
                "CLAUDE_PROJECT_DIR",
                self.workspace.to_string_lossy().to_string(),
            )
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return json!({
                    "kind": "warning",
                    "text": format!("Hook 启动失败（{}）：{error}", handler.command),
                })
            }
        };
        if let Some(mut sink) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            let payload = stdin.as_bytes().to_vec();
            tokio::spawn(async move {
                let _ = sink.write_all(&payload).await;
                let _ = sink.shutdown().await;
            });
        }
        let timeout = handler.timeout.max(Duration::from_millis(100));
        let result = tokio::time::timeout(timeout, child.wait_with_output()).await;
        match result {
            Err(_) => json!({
                "kind": "warning",
                "text": format!("Hook 超时（{} 秒，按无意见处理）：{}", timeout.as_secs(), handler.command),
            }),
            Ok(Err(error)) => json!({
                "kind": "warning",
                "text": format!("Hook 等待失败（{}）：{error}", handler.command),
            }),
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                let stderr = String::from_utf8_lossy(&output.stderr);
                interpret(event, output.status.code(), &stdout, &stderr)
            }
        }
    }
}

fn parse_group(event: HookEvent, group: &Value) -> Result<Option<HookGroup>, String> {
    let matcher = group
        .get("matcher")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && *text != "*")
        .map(str::to_string);
    let handlers = group
        .get("hooks")
        .and_then(Value::as_array)
        .ok_or_else(|| "缺少 hooks 数组".to_string())?;
    let mut parsed = Vec::new();
    for (index, handler) in handlers.iter().enumerate() {
        let kind = handler
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("command");
        if kind != "command" {
            return Err(format!(
                "第 {} 个处理器类型 {kind} 不受支持（只支持 command）",
                index + 1
            ));
        }
        if handler.get("async").and_then(Value::as_bool) == Some(true) {
            return Err(format!(
                "第 {} 个处理器使用了 async，当前不支持（只支持同步 command）",
                index + 1
            ));
        }
        let command = handler
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| format!("第 {} 个处理器缺少 command", index + 1))?;
        let timeout_secs = handler
            .get("timeout")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        parsed.push(Handler {
            command: command.to_string(),
            timeout: Duration::from_secs(timeout_secs),
        });
    }
    if parsed.is_empty() {
        return Ok(None);
    }
    Ok(Some(HookGroup {
        event,
        matcher,
        handlers: parsed,
    }))
}

/// Matcher syntax: `*`/empty match all; `A|B` or `A,B` exact names; anything
/// with other characters is an unanchored regular expression (Claude Code's
/// rules, so existing matchers keep working).
fn matches_pattern(pattern: &str, text: &str) -> bool {
    let pattern = pattern.trim();
    if pattern.is_empty() || pattern == "*" {
        return true;
    }
    let exact = pattern
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ' ' | ',' | '|'));
    if exact {
        return pattern
            .split(['|', ','])
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .any(|part| part == text);
    }
    regex::Regex::new(pattern)
        .map(|regex| regex.is_match(text))
        .unwrap_or(false)
}

/// The text a tool-event matcher is tested against: the tool name.
fn matcher_text(call: &ToolCall, _agent: Option<&str>) -> Option<String> {
    Some(call.name.clone())
}

fn parse_arguments(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
}

fn shell_command(script: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut command = tokio::process::Command::new("cmd");
        command.arg("/C").arg(script);
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = tokio::process::Command::new("bash");
        command.arg("-c").arg(script);
        command
    }
}

fn session_id() -> String {
    format!("duckweed-{}", std::process::id())
}

/// Turn one handler's exit code and output into a tagged verdict object.
fn interpret(event: HookEvent, code: Option<i32>, stdout: &str, stderr: &str) -> Value {
    let stdout = clip(stdout, MAX_STDOUT_BYTES);
    let stderr = clip(stderr, MAX_STDOUT_BYTES);
    if code == Some(2) {
        let reason = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        let reason = if reason.is_empty() {
            format!("{} 钩子要求阻止该动作", event.as_str())
        } else {
            reason.to_string()
        };
        return json!({ "kind": "block", "reason": reason });
    }
    if code != Some(0) {
        return json!({ "kind": "none" });
    }
    if let Ok(value) = serde_json::from_str::<Value>(stdout.trim()) {
        if let Some(result) = interpret_json(&value) {
            return result;
        }
    }
    // Plain stdout is model-visible context for the two events where the hook
    // is expected to contribute context (same convention as Claude Code); other
    // events only contribute through the JSON `additionalContext` field.
    if matches!(event, HookEvent::SessionStart | HookEvent::UserPromptSubmit)
        && !stdout.trim().is_empty()
    {
        return json!({ "kind": "context", "text": stdout.trim() });
    }
    json!({ "kind": "none" })
}

fn interpret_json(value: &Value) -> Option<Value> {
    let mut decision = None;
    let mut reason = None;
    let mut context = None;
    if let Some(block) = value.get("decision").and_then(Value::as_str) {
        if block.eq_ignore_ascii_case("block") {
            decision = Some("deny".to_string());
            reason = value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_string);
        }
    }
    if let Some(specific) = value.get("hookSpecificOutput") {
        if let Some(permission) = specific.get("permissionDecision").and_then(Value::as_str) {
            // `ask` cannot open an interactive prompt from inside a hook, so it
            // is treated as a denial with the hook's reason.
            if permission.eq_ignore_ascii_case("deny") || permission.eq_ignore_ascii_case("ask") {
                decision = Some("deny".to_string());
                reason = specific
                    .get("permissionDecisionReason")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .or(reason);
            }
        }
        if let Some(extra) = specific.get("additionalContext").and_then(Value::as_str) {
            if !extra.trim().is_empty() {
                context = Some(extra.trim().to_string());
            }
        }
    }
    if context.is_none() {
        if let Some(extra) = value.get("additionalContext").and_then(Value::as_str) {
            if !extra.trim().is_empty() {
                context = Some(extra.trim().to_string());
            }
        }
    }
    match (decision, reason, context) {
        (Some(_), reason, _) => Some(json!({
            "kind": "block",
            "reason": reason.unwrap_or_else(|| "钩子要求阻止该动作".to_string()),
        })),
        (None, _, Some(context)) => Some(json!({ "kind": "context", "text": context })),
        _ => None,
    }
}

/// Fold one tagged verdict into the running outcome.
fn merge_result(outcome: &mut HookOutcome, result: Value, context_allowed: bool) {
    match result.get("kind").and_then(Value::as_str) {
        Some("block") => {
            let reason = result
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("钩子要求阻止该动作");
            *outcome = HookOutcome::blocked(clip(reason, MAX_TEXT_CHARS));
        }
        Some("context") if context_allowed => {
            if let Some(text) = result.get("text").and_then(Value::as_str) {
                outcome.merge(HookOutcome::Continue {
                    context: Some(clip(text, MAX_TEXT_CHARS)),
                });
            }
        }
        _ => {}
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

    fn call(name: &str, arguments: &str) -> ToolCall {
        ToolCall::new("call-1", name, arguments)
    }

    fn hooks_from(value: Value) -> Hooks {
        let mut hooks = Hooks::empty();
        hooks.workspace = std::env::current_dir().expect("cwd");
        hooks.parse_document("测试", &value);
        assert!(hooks.warnings.is_empty(), "{:?}", hooks.warnings);
        hooks
    }

    fn command(script: &str) -> Value {
        json!({ "hooks": { "PreToolUse": [
            { "hooks": [ { "type": "command", "command": script } ] }
        ] } })
    }

    #[tokio::test]
    async fn exit_two_blocks_with_stderr_reason() {
        let hooks = hooks_from(command("cat >/dev/null; echo '禁止这个命令' >&2; exit 2"));
        let outcome = hooks
            .pre_tool_use(&call("bash", "{\"command\":\"ls\"}"), None)
            .await;
        match outcome {
            HookOutcome::Block { reason } => assert_eq!(reason, "禁止这个命令"),
            other => panic!("expected block, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn json_permission_decision_denies() {
        let hooks = hooks_from(command(
            r#"cat >/dev/null; printf '%s' '{"hookSpecificOutput":{"permissionDecision":"deny","permissionDecisionReason":"路径不允许"}}'"#,
        ));
        let outcome = hooks.pre_tool_use(&call("write", "{}"), None).await;
        assert_eq!(outcome, HookOutcome::blocked("路径不允许"));
    }

    #[tokio::test]
    async fn json_additional_context_is_returned() {
        let hooks = hooks_from(json!({ "hooks": { "PostToolUse": [
            { "hooks": [ { "command": "cat >/dev/null; printf '%s' '{\"hookSpecificOutput\":{\"additionalContext\":\"测试已通过\"}}'" } ] }
        ] } }));
        let context = hooks
            .post_tool_use(&call("bash", "{}"), "ok", false, None)
            .await;
        assert_eq!(context.as_deref(), Some("测试已通过"));
    }

    #[tokio::test]
    async fn matcher_filters_tool_names() {
        let hooks = hooks_from(json!({ "hooks": { "PreToolUse": [
            { "matcher": "bash|write", "hooks": [ { "command": "cat >/dev/null; exit 2" } ] }
        ] } }));
        assert!(hooks
            .pre_tool_use(&call("bash", "{}"), None)
            .await
            .is_blocked());
        assert!(hooks
            .pre_tool_use(&call("write", "{}"), None)
            .await
            .is_blocked());
        assert!(!hooks
            .pre_tool_use(&call("read", "{}"), None)
            .await
            .is_blocked());
    }

    #[tokio::test]
    async fn regex_matcher_is_unanchored() {
        assert!(matches_pattern("^mcp__ha__", "mcp__ha__TurnOn"));
        assert!(!matches_pattern("^mcp__ha__", "mcp__amap__x"));
        assert!(matches_pattern("Edit|Write", "Edit"));
        assert!(!matches_pattern("Edit|Write", "Read"));
    }

    #[tokio::test]
    async fn user_prompt_submit_can_block() {
        let hooks = hooks_from(json!({ "hooks": { "UserPromptSubmit": [
            { "hooks": [ { "command": "cat >/dev/null; echo '先读 README' >&2; exit 2" } ] }
        ] } }));
        let outcome = hooks.user_prompt_submit("帮我改代码").await;
        assert_eq!(outcome, HookOutcome::blocked("先读 README"));
    }

    #[tokio::test]
    async fn plain_stdout_is_context_for_session_and_prompt_hooks() {
        let hooks = hooks_from(json!({ "hooks": {
            "SessionStart": [{ "hooks": [{ "command": "echo '全局钩子上下文'" }] }],
            "UserPromptSubmit": [{ "hooks": [{ "command": "cat >/dev/null; echo '提示词钩子上下文'" }] }]
        } }));
        let context = hooks.session_start("startup").await;
        assert_eq!(context.as_deref(), Some("全局钩子上下文"));
        let outcome = hooks.user_prompt_submit("hi").await;
        assert_eq!(
            outcome,
            HookOutcome::Continue {
                context: Some("提示词钩子上下文".to_string())
            }
        );
    }

    #[tokio::test]
    async fn stop_hook_blocks_completion() {
        let hooks = hooks_from(json!({ "hooks": { "Stop": [
            { "hooks": [ { "command": "cat >/dev/null; printf '%s' '{\"decision\":\"block\",\"reason\":\"测试还没跑\"}'" } ] }
        ] } }));
        let outcome = hooks.stop("完成了").await;
        assert_eq!(outcome, HookOutcome::blocked("测试还没跑"));
    }

    #[tokio::test]
    async fn timeout_and_other_exit_codes_are_not_blocks() {
        let hooks = hooks_from(json!({ "hooks": { "PreToolUse": [
            { "hooks": [ { "command": "sleep 5", "timeout": 1 } ] }
        ] } }));
        let outcome = hooks.pre_tool_use(&call("bash", "{}"), None).await;
        assert!(!outcome.is_blocked(), "{outcome:?}");

        let hooks = hooks_from(json!({ "hooks": { "PreToolUse": [
            { "hooks": [ { "command": "exit 7" } ] }
        ] } }));
        assert!(!hooks
            .pre_tool_use(&call("bash", "{}"), None)
            .await
            .is_blocked());
    }

    #[tokio::test]
    async fn unsupported_handler_types_are_reported() {
        let mut hooks = Hooks::empty();
        hooks.parse_document(
            "测试",
            &json!({ "hooks": { "PreToolUse": [
                { "hooks": [ { "type": "prompt", "prompt": "x" } ] }
            ] } }),
        );
        assert!(
            hooks.warnings[0].contains("不受支持"),
            "{:?}",
            hooks.warnings
        );
        let mut hooks = Hooks::empty();
        hooks.parse_document("测试", &json!({ "hooks": { "Nope": [] } }));
        assert!(
            hooks.warnings[0].contains("不支持的事件"),
            "{:?}",
            hooks.warnings
        );
    }

    #[test]
    fn config_round_trips_through_summary() {
        let hooks = hooks_from(json!({ "hooks": {
            "PreToolUse": [{ "matcher": "bash", "hooks": [{ "command": "./check.sh" }] }],
            "SessionStart": [{ "hooks": [{ "command": "echo hi" }] }]
        } }));
        assert_eq!(hooks.groups.len(), 2);
        let summary = hooks.summary();
        assert!(summary.contains("PreToolUse"), "{summary}");
        assert!(summary.contains("2 个"), "{summary}");
        assert!(
            hooks.dump().contains("PreToolUse[bash] ./check.sh"),
            "{}",
            hooks.dump()
        );
    }

    #[test]
    fn project_hooks_load_only_when_trusted() {
        let workspace = std::env::temp_dir().join(format!(
            "duckweed-hooks-ws-{}-{}",
            std::process::id(),
            crate::session::now_secs()
        ));
        let home = workspace.join("home");
        let project = workspace.join(".duckweed");
        std::fs::create_dir_all(&project).expect("dirs");
        std::fs::write(
            project.join("hooks.json"),
            r#"{"hooks":{"PreToolUse":[{"hooks":[{"command":"exit 0"}]}]}}"#,
        )
        .expect("hooks");
        let trusted = Hooks::load(&workspace, &home, true, Vec::new());
        assert!(!trusted.is_empty());
        let untrusted = Hooks::load(&workspace, &home, false, Vec::new());
        assert!(untrusted.is_empty());
        assert!(
            untrusted.warnings[0].contains("未受信任"),
            "{:?}",
            untrusted.warnings
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn missing_files_are_not_an_error() {
        let hooks = Hooks::load(
            Path::new("/nonexistent-work"),
            Path::new("/nonexistent-home"),
            true,
            Vec::new(),
        );
        assert!(hooks.is_empty());
    }
}
