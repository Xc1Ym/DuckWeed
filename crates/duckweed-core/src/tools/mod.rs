//! Built-in tools exposed to the model.

use std::path::Path;
use std::time::Duration;

use harness_llm::{ToolCall, ToolDefinition};
use serde_json::{json, Value};

mod edit;
mod grep;
pub(crate) mod guard;
pub(crate) mod plan;
mod pwsh;
pub(crate) mod registry;
mod webfetch;
pub mod websearch;

pub(crate) const MAX_OUTPUT: usize = 12_000;

/// Wall-clock budget for one bash call when the model does not ask for more.
const BASH_TIMEOUT_DEFAULT_SECS: u64 = 300;
/// Upper bound for an explicit `timeout_secs` request.
const BASH_TIMEOUT_MAX_SECS: u64 = 3_600;
const BASH_TIMEOUT_MIN_SECS: u64 = 1;
/// Absolute ceiling for the environment overrides.
const BASH_TIMEOUT_LIMIT_SECS: u64 = 86_400;

/// Resolved bash timeouts for this process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BashLimits {
    pub default_secs: u64,
    pub max_secs: u64,
}

impl BashLimits {
    pub(crate) fn defaults() -> Self {
        Self {
            default_secs: BASH_TIMEOUT_DEFAULT_SECS,
            max_secs: BASH_TIMEOUT_MAX_SECS,
        }
    }

    /// Defaults overridden by `DUCKWEED_BASH_TIMEOUT_SECS` and
    /// `DUCKWEED_BASH_MAX_TIMEOUT_SECS`.
    pub(crate) fn from_env() -> Result<Self, String> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Same rules as [`BashLimits::from_env`] over an arbitrary source, which
    /// keeps the parsing testable without touching the environment.
    fn from_lookup<F>(lookup: F) -> Result<Self, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let defaults = Self::defaults();
        let default_secs = number(
            &lookup,
            "DUCKWEED_BASH_TIMEOUT_SECS",
            BASH_TIMEOUT_MIN_SECS,
            BASH_TIMEOUT_LIMIT_SECS,
        )?
        .unwrap_or(defaults.default_secs);
        let max_secs = number(
            &lookup,
            "DUCKWEED_BASH_MAX_TIMEOUT_SECS",
            BASH_TIMEOUT_MIN_SECS,
            BASH_TIMEOUT_LIMIT_SECS,
        )?
        .unwrap_or(defaults.max_secs);
        if default_secs > max_secs {
            return Err(format!(
                "环境变量 DUCKWEED_BASH_TIMEOUT_SECS（{default_secs} 秒）不能大于 DUCKWEED_BASH_MAX_TIMEOUT_SECS（{max_secs} 秒）"
            ));
        }
        Ok(Self {
            default_secs,
            max_secs,
        })
    }
}

fn number<F>(lookup: &F, name: &str, min: u64, max: u64) -> Result<Option<u64>, String>
where
    F: Fn(&str) -> Option<String>,
{
    let Some(raw) = lookup(name) else {
        return Ok(None);
    };
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let value: u64 = raw
        .parse()
        .map_err(|_| format!("环境变量 {name} 的值 {raw:?} 不是非负整数"))?;
    if value < min || value > max {
        return Err(format!(
            "环境变量 {name} 的值 {value} 超出允许范围 {min}–{max}"
        ));
    }
    Ok(Some(value))
}

/// Shared HTTP client for web tools (identified with our own user agent).
pub(crate) fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("duckweed/0.1 (+https://github.com/Xc1Ym/duckweed)")
        .timeout(Duration::from_secs(30))
        .build()
        .expect("build HTTP client")
}

pub fn definitions(services: &crate::app::Services) -> Vec<ToolDefinition> {
    let limits = services.limits.bash;
    let mut tools = vec![
        ToolDefinition::new(
            "bash",
            format!(
                "在系统 shell 中执行命令并返回 stdout/stderr（危险命令会被拒绝）。默认超时 {} 秒；命令确实需要更久时，用 timeout_secs 申请更长的时间（上限 {} 秒）。                 需要长时间运行或需要边跑边看输出的命令（扫描、监听、构建），用 background=true 转到后台任务，再用 task_output / task_stop / task_list 管理。",
                limits.default_secs, limits.max_secs
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的 shell 命令" },
                    "timeout_secs": { "type": "integer", "description": "超时秒数，默认 300；需要更长时间时由你显式提高" },
                    "background": { "type": "boolean", "description": "为 true 时立刻返回任务 ID，命令在后台继续运行" }
                },
                "required": ["command"]
            }),
        ),
        ToolDefinition::new(
            "task_output",
            "读取后台任务的新输出（只返回上次读取之后的部分，自动带状态与耗时）。\n\
             后台任务用 bash 的 background=true 启动。wait_secs 可等待新输出或任务结束（默认 0，上限 120）。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务 ID，如 t1" },
                    "wait_secs": { "type": "integer", "description": "最多等待秒数，默认 0，上限 120" },
                    "max_chars": { "type": "integer", "description": "单次返回字符上限，默认 12000" }
                },
                "required": ["task_id"]
            }),
        ),
        ToolDefinition::new(
            "task_stop",
            "终止一个后台任务，连同它启动的子进程一起结束。",
            json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string", "description": "任务 ID，如 t1" }
                },
                "required": ["task_id"]
            }),
        ),
        ToolDefinition::new(
            "task_list",
            "列出当前所有后台任务、状态、耗时与可用操作。",
            json!({ "type": "object", "properties": {} }),
        ),
        ToolDefinition::new(
            "shell_open",
            format!(
                "打开一个交互式 PTY 会话（真实终端），用于 ssh、msfconsole、python、sqlmap 等需要交互的程序。\n\
                 打开后用 shell_send 发送输入、shell_read 读取输出、shell_close 关闭；最多同时 {} 个。\n\
                 只读性质的一次性命令请直接用 bash 或 background=true。",
                crate::tasks::MAX_SHELLS_TOOL
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "可选：在会话里直接运行的命令，默认登录 shell" },
                    "name": { "type": "string", "description": "可选：会话名字，便于在 /tasks 里辨认" }
                }
            }),
        ),
        ToolDefinition::new(
            "shell_send",
            "向交互式会话发送输入（默认在末尾追加回车）。发送前想一想程序是否已经准备好接收输入。",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "会话 ID，如 s1" },
                    "text": { "type": "string", "description": "要发送的文本（可为空，配合 enter=true 只发回车）" },
                    "enter": { "type": "boolean", "description": "是否追加回车，默认 true" }
                },
                "required": ["session_id"]
            }),
        ),
        ToolDefinition::new(
            "shell_read",
            "读取交互式会话的新输出（只返回上次读取之后的部分）。wait_secs 可等待更多输出（默认 0，上限 120）。",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "会话 ID，如 s1" },
                    "wait_secs": { "type": "integer", "description": "最多等待秒数，默认 0，上限 120" },
                    "max_chars": { "type": "integer", "description": "单次返回字符上限，默认 12000" }
                },
                "required": ["session_id"]
            }),
        ),
        ToolDefinition::new(
            "shell_close",
            "关闭一个交互式会话，并终止其中的进程。",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string", "description": "会话 ID，如 s1" }
                },
                "required": ["session_id"]
            }),
        ),
        ToolDefinition::new(
            "shell_list",
            "列出当前所有交互式会话、状态与耗时。",
            json!({ "type": "object", "properties": {} }),
        ),
        ToolDefinition::new(
            "pwsh",
            format!(
                "在 Windows 上用 PowerShell 7（pwsh）执行命令并返回 stdout/stderr。\
                 只支持 PowerShell 7：检测到 5.1 或其他大版本时会拒绝执行并要求用户处理。\
                 命令必须是合法的 PowerShell 7 语法（cmdlet + 参数，不要用 bash 写法）；\
                 所有删除命令（Remove-Item / ri / rm / del / rd / Clear-Content 等）都被禁止。\
                 默认超时 {} 秒，可用 timeout_secs 申请更长时间（上限 {} 秒）。",
                limits.default_secs, limits.max_secs
            ),
            json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "要执行的 PowerShell 7 命令" },
                    "timeout_secs": { "type": "integer", "description": "超时秒数，默认 300；需要更长时间时由你显式提高" }
                },
                "required": ["command"]
            }),
        ),
        ToolDefinition::new(
            "subagent",
            format!(
                "把任务拆成互不依赖的切片，派发给子代理并行执行。一次 1–{} 个；\n\
             每个子任务必须写清 goal（做什么）和 done_when（结束条件）。\n\
             子代理拥有独立的上下文和同样的工具/权限，但不能再派发子代理；\n\
             wait=true（默认）时阻塞到整批结束并返回每个报告；wait=false 时立即返回子代理 ID，\n\
             可继续其它工作，之后用 subagent_result / subagent_status 取结果（本轮结束前未取完的会自动收集）。\n\
             子任务可用 model 指定更便宜/更快的模型；子代理之间会共享「同伴进展」。\n\
             适用：多个独立目录/文件的排查、并行验证多个假设、分别阅读多份材料。\n\
             不适用：有先后依赖的步骤、需要边做边看结果的探索。",
                services.limits.max_subagents
            ),
            json!({
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "子任务列表，1–3 个",
                        "minItems": 1,
                        "maxItems": 3,
                        "items": {
                            "type": "object",
                            "properties": {
                                "name": { "type": "string", "description": "短名字，用于报告和审批提示" },
                                "goal": { "type": "string", "description": "这个子代理要完成什么" },
                                "done_when": { "type": "string", "description": "结束条件：满足即停止并报告" },
                                "max_rounds": { "type": "integer", "description": "轮次预算，默认 30，上限 100" },
                                "timeout_secs": { "type": "integer", "description": "超时秒数，默认 600，30–3600" },
                                "model": { "type": "string", "description": "可选：这个子代理使用的模型 ID（默认与主 Agent 相同）" }
                            },
                            "required": ["goal", "done_when"]
                        }
                    }
                },
                "required": ["tasks"]
            }),
        ),
        ToolDefinition::new(
            "subagent_status",
            "列出后台子代理（wait=false 启动的）的状态、耗时与最近进展。",
            json!({ "type": "object", "properties": {} }),
        ),
        ToolDefinition::new(
            "subagent_result",
            "取一个后台子代理的报告；还没结束时最多等 wait_secs 秒（默认 0，上限 120）。",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "子代理 ID，见 subagent_status" },
                    "wait_secs": { "type": "integer", "description": "最多等待秒数，默认 0，上限 120" }
                },
                "required": ["id"]
            }),
        ),
        ToolDefinition::new(
            "subagent_cancel",
            "取消后台子代理；不填 id 时取消全部。",
            json!({
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "可选：子代理 ID；不填取消全部" }
                }
            }),
        ),
        ToolDefinition::new(
            "memory_save",
            "保存一条跨会话记忆（下次会话仍能检索到）。用于用户明确要求记住的偏好、项目约定、\n\
             环境事实或结论；不要保存一次性进度、猜测或密钥。",
            json!({
                "type": "object",
                "properties": {
                    "content": { "type": "string", "description": "记忆正文；第一行作为标题（≤2000 字符）" },
                    "tags": { "type": "array", "items": { "type": "string" }, "description": "可选标签，最多 8 个" },
                    "scope": { "type": "string", "enum": ["project", "user"], "description": "project=当前工作区（默认），user=全局" }
                },
                "required": ["content"]
            }),
        ),
        ToolDefinition::new(
            "memory_search",
            "检索跨会话记忆，返回最相关的若干条。",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "检索关键词" },
                    "limit": { "type": "integer", "description": "最多返回条数，默认 5，上限 20" }
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::new(
            "memory_remove",
            "按编号删除一条跨会话记忆（编号来自 /memory 或 memory_search 的结果）。",
            json!({
                "type": "object",
                "properties": {
                    "index": { "type": "integer", "description": "记忆编号（从 1 开始）" }
                },
                "required": ["index"]
            }),
        ),
        ToolDefinition::new(
            "skill",
            "加载一个技能的完整说明（SKILL.md）。系统提示里只列出技能名和描述；\n\
             任务匹配时用这个工具读取正文，再按说明执行。",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "技能名，见系统提示的技能列表" },
                    "arguments": { "type": "string", "description": "可选：替换技能正文里的 $ARGUMENTS" }
                },
                "required": ["name"]
            }),
        ),
        ToolDefinition::new(
            "skill_install",
            "从一个 http(s) 链接下载 SKILL.md 并安装到工作区（`.duckweed/skills/<名字>/SKILL.md`），\n\
             安装后立即可用。用户给出技能链接并要求安装时使用。",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "SKILL.md 的 http(s) 链接" },
                    "name": { "type": "string", "description": "可选：指定技能名，默认取 frontmatter 或链接" },
                    "scope": {
                        "type": "string",
                        "enum": ["project", "global"],
                        "description": "安装位置：project=当前工作区（默认），global=~/.duckweed/skills 全局可用"
                    }
                },
                "required": ["url"]
            }),
        ),
        ToolDefinition::new(
            "read",
            "读取文件内容或列出目录项。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件或目录路径" },
                    "offset": { "type": "integer", "description": "起始行号（从 1 开始）" },
                    "limit": { "type": "integer", "description": "最多读取行数" }
                },
                "required": ["path"]
            }),
        ),
        ToolDefinition::new(
            "edit",
            "对已有文件做精确字符串替换（默认只替换第一处）。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "文件路径" },
                    "old_string": { "type": "string", "description": "要替换的原文" },
                    "new_string": { "type": "string", "description": "替换后的内容" },
                    "replace_all": { "type": "boolean", "description": "是否替换全部匹配" }
                },
                "required": ["path", "old_string", "new_string"]
            }),
        ),
        ToolDefinition::new(
            "grep",
            "按正则或字面量搜索文件内容，返回路径、行号和匹配行。",
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "搜索模式" },
                    "path": { "type": "string", "description": "文件或目录，默认当前目录" },
                    "include": { "type": "string", "description": "只搜索匹配此后缀/名称的文件" },
                    "max_results": { "type": "integer", "description": "最多返回条数，默认 100" }
                },
                "required": ["pattern"]
            }),
        ),
        ToolDefinition::new(
            "web_fetch",
            "抓取网页或 HTTP 内容的文本（自动跟随重定向）。",
            json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "http/https URL" }
                },
                "required": ["url"]
            }),
        ),
        ToolDefinition::new(
            "web_search",
            "检索网页，返回标题、链接和摘要。默认按配置和可用 API Key 在 DeepSeek / Brave / DuckDuckGo 之间自动选择（环境变量 DEEPSEEK_API_KEY、BRAVE_SEARCH_API_KEY，或有 DUCKWEED_SEARCH_PROVIDER 指定）。provider=fofa 时改用 FOFA 网络空间资产搜索引擎，查询必须写 FOFA 语法（如 app=\"Apache\"、ip=\"192.0.2.0/24\"），需要 FOFA_API_KEY，且不会由 auto 选中。",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "搜索关键词；provider=fofa 时使用 FOFA 查询语法（如 app=\"Apache\"）" },
                    "max_results": { "type": "integer", "description": "最多返回条数，默认 8" },
                    "provider": {
                        "type": "string",
                        "enum": ["auto", "deepseek", "brave", "duckduckgo", "fofa"],
                        "description": "搜索服务；默认 auto（按 API Key 选择 Web 搜索后端）"
                    }
                },
                "required": ["query"]
            }),
        ),
        ToolDefinition::new(
            "write",
            "写入文本文件（自动创建父目录）；路径以 / 结尾或 mkdir=true 时创建目录。",
            json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "目标路径" },
                    "content": { "type": "string", "description": "写入内容；创建目录时忽略" },
                    "mkdir": { "type": "boolean", "description": "为 true 时创建目录" }
                },
                "required": ["path"]
            }),
        ),
    ];
    // `pwsh` only exists on Windows; advertising it elsewhere would invite
    // calls that can never succeed.
    if !pwsh::available() {
        tools.retain(|tool| tool.name != "pwsh");
    }
    // Plugin tools are appended last so a plugin can never shadow a built-in.
    tools.extend(services.plugins.get().tool_definitions());
    tools
}

/// Run a tool call without user approval. Production code goes through
/// [`execute_with`]; this is the convenience entry for tests.
#[cfg(test)]
pub async fn execute(call: &ToolCall, services: &crate::app::Services) -> String {
    execute_with(call, false, services).await
}

/// Whether a call may overlap with other calls in the same model turn.
///
/// Only read-only tools qualify. `skill` is read-only for permissions but
/// mutates the active-skill registry, and `subagent` runs its own batch, so
/// both stay exclusive; MCP tools follow the server's own read-only hint.
/// Run a tool call. `allow_deletion` is only true when the *user* approved a
/// deletion prompt: the model can never talk itself past the delete guard.
pub async fn execute_with(
    call: &ToolCall,
    allow_deletion: bool,
    services: &crate::app::Services,
) -> String {
    let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
    let tasks = &services.tasks;
    let memory = &services.memory;
    let subagents = &services.subagents;
    let Some(spec) = registry::spec_of(&call.name) else {
        return match crate::plugins::execute_tool(&call.name, &call.arguments, &services.plugins)
            .await
        {
            Some(output) => output,
            None => format!("未知工具：{}", call.name),
        };
    };
    match spec.tool {
        registry::ToolName::Bash => run_bash(&args, allow_deletion, services).await,
        registry::ToolName::Pwsh => pwsh::run(&args, allow_deletion, services.limits.bash).await,
        registry::ToolName::Read => run_read(&args),
        registry::ToolName::Write => run_write(&args),
        registry::ToolName::Edit => edit::run(&args),
        registry::ToolName::Grep => grep::run(&args),
        registry::ToolName::WebFetch => webfetch::run(&args).await,
        registry::ToolName::WebSearch => websearch::run(&args, &services.search.get()).await,
        registry::ToolName::TaskOutput => crate::tasks::tool_task_output(&args, tasks).await,
        registry::ToolName::TaskStop => crate::tasks::tool_task_stop(&args, tasks).await,
        registry::ToolName::TaskList => crate::tasks::tool_task_list(tasks),
        registry::ToolName::ShellOpen => crate::tasks::tool_shell_open(&args, tasks).await,
        registry::ToolName::ShellSend => crate::tasks::tool_shell_send(&args, tasks).await,
        registry::ToolName::ShellRead => crate::tasks::tool_shell_read(&args, tasks).await,
        registry::ToolName::ShellClose => crate::tasks::tool_shell_close(&args, tasks).await,
        registry::ToolName::ShellList => crate::tasks::tool_shell_list(tasks),
        registry::ToolName::MemorySave => crate::memory::tool_save(&args, memory),
        registry::ToolName::MemorySearch => crate::memory::tool_search(&args, memory),
        registry::ToolName::MemoryRemove => crate::memory::tool_remove(&args, memory),
        registry::ToolName::SubagentStatus => crate::subagent::tool_status(subagents),
        registry::ToolName::SubagentResult => crate::subagent::tool_result(&args, subagents).await,
        registry::ToolName::SubagentCancel => crate::subagent::tool_cancel(&args, subagents),
        // These need the run context (permission gate, child dispatch) and are
        // handled by the agent loop before the generic dispatch.
        registry::ToolName::Subagent
        | registry::ToolName::Skill
        | registry::ToolName::SkillInstall => {
            format!("工具 {} 需要运行上下文，必须由 Agent 循环处理", spec.name)
        }
    }
}

async fn run_bash(args: &Value, allow_deletion: bool, services: &crate::app::Services) -> String {
    let Some(command) = args.get("command").and_then(Value::as_str) else {
        return "参数错误：缺少 command".to_string();
    };
    if let Some(reason) = guard::bash_catastrophic(command) {
        return reason;
    }
    if !allow_deletion {
        if let Some(what) = guard::bash_deletion(command) {
            return guard::deletion_refusal(&what);
        }
    }
    if args
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return crate::tasks::tool_background(command, &services.tasks).await;
    }
    let limits = services.limits.bash;
    let (timeout_secs, capped) =
        resolve_timeout(args.get("timeout_secs").and_then(Value::as_u64), limits);

    let mut builder = tokio::process::Command::new("bash");
    builder
        .arg("-lc")
        .arg(command)
        // Same capture setup as `Command::output`, but with a handle we can
        // still kill when the timeout fires.
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Own process group, so a timeout can take down everything the command
    // started instead of only the shell.
    #[cfg(unix)]
    builder.process_group(0);
    let child = match builder.spawn() {
        Ok(child) => child,
        Err(error) => return format!("命令执行失败：{error}"),
    };
    let pid = child.id();
    let wait = child.wait_with_output();
    tokio::pin!(wait);
    let sleep = tokio::time::sleep(Duration::from_secs(timeout_secs));
    tokio::pin!(sleep);
    let finished = tokio::select! {
        result = &mut wait => Some(result),
        _ = &mut sleep => None,
    };

    match finished {
        Some(Ok(output)) => format_output(&output),
        Some(Err(error)) => format!("命令执行失败：{error}"),
        None => {
            kill_process_group(pid).await;
            let mut message = format!("命令超时：已超过 {timeout_secs} 秒，进程已终止。");
            if let Some(note) = capped {
                message.push_str(&note);
            }
            message.push_str(&format!(
                "若该命令确实需要更长时间，请提高 timeout_secs（当前上限 {} 秒）后重试。",
                limits.max_secs
            ));
            message
        }
    }
}

/// Resolve one call's timeout: the model's request clamped to the allowed
/// range, plus a note when the request had to be capped.
fn resolve_timeout(requested: Option<u64>, limits: BashLimits) -> (u64, Option<String>) {
    let timeout = requested
        .unwrap_or(limits.default_secs)
        .clamp(BASH_TIMEOUT_MIN_SECS, limits.max_secs);
    let capped = requested
        .filter(|value| *value > limits.max_secs)
        .map(|value| {
            format!(
                "你申请的 {value} 秒超过上限，已按 {} 秒执行。",
                limits.max_secs
            )
        });
    (timeout, capped)
}

fn format_output(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let code = output.status.code().unwrap_or(-1);
    let mut result = format!("exit_code={code}\n");
    if !stdout.trim().is_empty() {
        result.push_str(&format!("stdout:\n{}\n", truncate(&stdout)));
    }
    if !stderr.trim().is_empty() {
        result.push_str(&format!("stderr:\n{}\n", truncate(&stderr)));
    }
    if stdout.trim().is_empty() && stderr.trim().is_empty() {
        result.push_str("(无输出)");
    }
    truncate(&result)
}

/// Kill everything the command started.
///
/// The shell leads its own process group, so the negated pid reaches the whole
/// tree; killing only the shell would leave a backgrounded scan running.
#[cfg(unix)]
pub(crate) async fn kill_process_group(pid: Option<u32>) {
    let Some(pid) = pid else {
        return;
    };
    for program in ["/bin/kill", "kill"] {
        let killed = tokio::process::Command::new(program)
            .arg("-KILL")
            .arg("--")
            .arg(format!("-{pid}"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
            .is_ok_and(|status| status.success());
        if killed {
            return;
        }
    }
}

#[cfg(not(unix))]
async fn kill_process_group(_pid: Option<u32>) {}

fn run_read(args: &Value) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return "参数错误：缺少 path".to_string();
    };
    let target = Path::new(path);
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) => return format!("读取失败：{error}"),
    };
    if metadata.is_dir() {
        let mut entries: Vec<String> = Vec::new();
        match std::fs::read_dir(target) {
            Ok(read_dir) => {
                for entry in read_dir.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let suffix = if entry.path().is_dir() { "/" } else { "" };
                    entries.push(format!("{name}{suffix}"));
                }
            }
            Err(error) => return format!("读取目录失败：{error}"),
        }
        entries.sort();
        return truncate(&format!(
            "目录 {path}（{} 项）：\n{}",
            entries.len(),
            entries.join("\n")
        ));
    }
    let bytes = match std::fs::read(target) {
        Ok(bytes) => bytes,
        Err(error) => return format!("读取失败：{error}"),
    };
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let offset = args
        .get("offset")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(2000)
        .clamp(1, 5000) as usize;
    let lines: Vec<String> = text
        .lines()
        .skip(offset - 1)
        .take(limit)
        .enumerate()
        .map(|(index, line)| format!("{:>5}\t{line}", offset + index))
        .collect();
    truncate(&lines.join("\n"))
}

fn run_write(args: &Value) -> String {
    let Some(path) = args.get("path").and_then(Value::as_str) else {
        return "参数错误：缺少 path".to_string();
    };
    let content = args.get("content").and_then(Value::as_str).unwrap_or("");
    let mkdir = args.get("mkdir").and_then(Value::as_bool).unwrap_or(false);
    let target = Path::new(path);
    if mkdir || path.ends_with('/') {
        return match std::fs::create_dir_all(target) {
            Ok(()) => format!("已创建目录：{path}"),
            Err(error) => format!("创建目录失败：{error}"),
        };
    }
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(error) = std::fs::create_dir_all(parent) {
                return format!("创建父目录失败：{error}");
            }
        }
    }
    match std::fs::write(target, content) {
        Ok(()) => format!("已写入 {path}（{} 字节）", content.len()),
        Err(error) => format!("写入失败：{error}"),
    }
}

pub(crate) fn truncate(text: &str) -> String {
    clip_text(text, MAX_OUTPUT)
}

/// Clip text to `max` characters, marking that it was cut.
pub(crate) fn clip_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push_str("\n…（输出已截断）");
        out
    }
}

#[cfg(test)]
mod tests {
    /// Empty services for the tool tests: no hooks, plugins or servers.
    fn services() -> crate::app::Services {
        crate::app::Services::empty()
    }

    use super::*;

    #[test]
    fn concurrency_follows_the_tool_access_rules() {
        let plan = |name: &str, arguments: &str| {
            plan::plan(&ToolCall::new("c", name, arguments.to_string()), false)
        };
        // Path reads overlap with each other; without a path they run alone.
        for name in ["read", "grep"] {
            let read = plan(name, r#"{"path":"a.md"}"#);
            assert!(
                !read.exclusive && read.writes.is_empty(),
                "{name} may overlap"
            );
            assert!(
                plan(name, "{}").exclusive,
                "{name} without a path must run alone"
            );
        }
        for name in ["web_fetch", "web_search"] {
            let step = plan(name, "{}");
            assert!(
                !step.exclusive && step.writes.is_empty(),
                "{name} touches no local state"
            );
        }
        // Writes name the file they change, so the scheduler can decide which
        // pairs conflict instead of blocking every write.
        let write = plan("write", r#"{"path":"a.md"}"#);
        assert!(!write.writes.is_empty(), "a write names its path");
        for name in ["bash", "pwsh", "subagent", "plugin__deploy"] {
            assert!(
                plan(name, r#"{"command":"x"}"#).exclusive,
                "{name} must own the machine or the run"
            );
        }
        assert!(
            plan("mcp__server__tool", "{}").exclusive,
            "an unknown MCP tool must be treated as exclusive"
        );
    }

    #[tokio::test]
    async fn background_and_shell_tools_are_dispatched() {
        let services = services();

        let start = ToolCall::new(
            "call-bg",
            "bash",
            json!({ "command": "echo hi-background", "background": true }).to_string(),
        );
        let message = execute_with(&start, false, &services).await;
        assert!(message.contains("已在后台启动任务"), "{message}");
        let id = message
            .split("任务 ")
            .nth(1)
            .and_then(|rest| rest.split('。').next())
            .unwrap_or_default()
            .to_string();
        assert!(!id.is_empty(), "{message}");

        let mut finished = false;
        let mut output = String::new();
        for _ in 0..40 {
            let call = ToolCall::new(
                "call-out",
                "task_output",
                json!({ "task_id": id, "wait_secs": 5 }).to_string(),
            );
            output = execute_with(&call, false, &services).await;
            if output.contains("已退出") {
                finished = true;
                break;
            }
        }
        assert!(finished, "{output}");
        assert!(output.contains("hi-background"), "{output}");

        let stop = ToolCall::new(
            "call-stop",
            "task_stop",
            json!({ "task_id": id }).to_string(),
        );
        let stopped = execute_with(&stop, false, &services).await;
        assert!(stopped.contains("已经结束"), "{stopped}");

        let list = ToolCall::new("call-list", "task_list", "{}".to_string());
        assert!(execute_with(&list, false, &services)
            .await
            .contains("后台任务"));
        let shells = ToolCall::new("call-shells", "shell_list", "{}".to_string());
        assert!(execute_with(&shells, false, &services)
            .await
            .contains("会话"));
    }

    #[test]
    fn definitions_cover_common_harness_tools() {
        let services = services();

        let tools = definitions(&services);
        let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
        for expected in [
            "bash",
            "read",
            "write",
            "edit",
            "grep",
            "web_fetch",
            "web_search",
            "task_output",
            "task_stop",
            "task_list",
            "subagent_status",
            "subagent_result",
            "subagent_cancel",
            "shell_open",
            "shell_send",
            "shell_read",
            "shell_close",
            "shell_list",
            "memory_save",
            "memory_search",
            "memory_remove",
            "subagent_status",
            "subagent_result",
            "subagent_cancel",
        ] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }
        // `pwsh` exists for Windows sessions only.
        assert_eq!(
            names.contains(&"pwsh"),
            cfg!(windows),
            "pwsh must be advertised exactly on Windows"
        );
    }

    #[tokio::test]
    async fn bash_refuses_every_delete_command() {
        let services = services();

        for command in [
            "rm -rf build",
            "rm file.txt",
            "sudo rm -rf /tmp/x",
            "find . -name '*.tmp' -delete",
            "bash -c 'rm -rf x'",
        ] {
            let call = ToolCall::new(
                "c1",
                "bash",
                serde_json::json!({ "command": command }).to_string(),
            );
            let output = execute(&call, &services).await;
            assert!(
                output.contains("安全策略拒绝") && output.contains("删除"),
                "{command} -> {output}"
            );
        }
    }

    #[tokio::test]
    async fn deletion_runs_only_with_user_approval() {
        let services = services();

        let dir = std::env::temp_dir().join(format!("duckweed-del-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let target = dir.join("victim.txt");
        std::fs::write(&target, "x").expect("write");
        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({ "command": format!("rm -f {}", target.display()) }).to_string(),
        );

        // Without approval the guard refuses and the file survives.
        let refused = execute(&call, &services).await;
        assert!(refused.contains("安全策略拒绝"), "{refused}");
        assert!(target.exists(), "unapproved deletion must not run");

        // With explicit user approval it executes.
        let ran = execute_with(&call, true, &services).await;
        assert!(ran.contains("exit_code=0"), "{ran}");
        assert!(!target.exists(), "approved deletion must run");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn catastrophic_commands_stay_blocked_even_when_approved() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({ "command": "mkfs.ext4 /dev/null" }).to_string(),
        );
        let output = execute_with(&call, true, &services).await;
        assert!(output.contains("安全策略拒绝"), "{output}");
    }

    #[tokio::test]
    async fn bash_still_runs_harmless_commands() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({ "command": "echo ok" }).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("exit_code=0"), "{output}");
        assert!(output.contains("ok"), "{output}");
    }

    #[tokio::test]
    async fn pwsh_tool_is_wired_into_dispatch() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "pwsh",
            serde_json::json!({ "command": "Remove-Item -Recurse .\\x" }).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("安全策略拒绝"), "{output}");
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "duckweed-tools-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[tokio::test]
    async fn write_then_read_file() {
        let services = services();

        let dir = temp_dir("rw");
        let path = dir.join("sub").join("note.txt");
        let write = ToolCall::new(
            "c1",
            "write",
            serde_json::json!({
                "path": path.to_string_lossy(),
                "content": "hello\nworld",
            })
            .to_string(),
        );
        let output = execute(&write, &services).await;
        assert!(output.contains("已写入"), "{output}");
        let read = ToolCall::new(
            "c2",
            "read",
            serde_json::json!({"path": path.to_string_lossy()}).to_string(),
        );
        let output = execute(&read, &services).await;
        assert!(output.contains("hello"), "{output}");
        assert!(output.contains("world"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn read_lists_directory() {
        let services = services();

        let dir = temp_dir("dir");
        std::fs::create_dir_all(dir.join("child")).expect("mkdir");
        let call = ToolCall::new(
            "c1",
            "read",
            serde_json::json!({"path": dir.to_string_lossy()}).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("child/"), "{output}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bash_runs_command() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({"command": "printf duckweed"}).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("duckweed"), "{output}");
        assert!(output.contains("exit_code=0"), "{output}");
    }

    #[tokio::test]
    async fn bash_blocks_dangerous_command() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({"command": "rm -rf /"}).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("安全策略"), "{output}");
    }

    #[test]
    fn bash_description_states_the_default_and_the_limit() {
        let services = services();

        let bash = definitions(&services)
            .into_iter()
            .find(|tool| tool.name == "bash")
            .expect("bash tool");
        assert!(bash.description.contains("300 秒"), "{}", bash.description);
        assert!(bash.description.contains("3600 秒"), "{}", bash.description);
        assert!(
            bash.description.contains("timeout_secs"),
            "{}",
            bash.description
        );
    }

    #[test]
    fn resolve_timeout_defaults_clamps_and_explains() {
        let limits = BashLimits::defaults();
        assert_eq!(resolve_timeout(None, limits), (300, None));
        assert_eq!(resolve_timeout(Some(900), limits), (900, None));
        assert_eq!(resolve_timeout(Some(0), limits), (1, None));

        let (timeout, note) = resolve_timeout(Some(100_000), limits);
        assert_eq!(timeout, 3_600);
        let note = note.expect("capped note");
        assert!(note.contains("100000"), "{note}");
        assert!(note.contains("3600"), "{note}");
    }

    #[test]
    fn bash_limits_read_the_environment_overrides() {
        let limits = BashLimits::from_lookup(|name| match name {
            "DUCKWEED_BASH_TIMEOUT_SECS" => Some("600".to_string()),
            "DUCKWEED_BASH_MAX_TIMEOUT_SECS" => Some("7200".to_string()),
            _ => None,
        })
        .expect("limits");
        assert_eq!(limits.default_secs, 600);
        assert_eq!(limits.max_secs, 7_200);

        assert_eq!(
            BashLimits::from_lookup(|_| None).expect("defaults"),
            BashLimits::defaults()
        );
    }

    #[test]
    fn bash_limits_reject_bad_values() {
        for (name, value) in [
            ("DUCKWEED_BASH_TIMEOUT_SECS", "soon"),
            ("DUCKWEED_BASH_TIMEOUT_SECS", "0"),
            ("DUCKWEED_BASH_MAX_TIMEOUT_SECS", "999999"),
        ] {
            let error =
                BashLimits::from_lookup(|lookup| (lookup == name).then(|| value.to_string()))
                    .expect_err("invalid value must fail");
            assert!(error.contains(name), "{error}");
        }

        let error = BashLimits::from_lookup(|name| match name {
            "DUCKWEED_BASH_TIMEOUT_SECS" => Some("900".to_string()),
            "DUCKWEED_BASH_MAX_TIMEOUT_SECS" => Some("600".to_string()),
            _ => None,
        })
        .expect_err("default above max must fail");
        assert!(error.contains("不能大于"), "{error}");
    }

    #[tokio::test]
    async fn bash_timeout_tells_the_model_how_to_ask_for_more() {
        let services = services();

        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({"command": "sleep 5", "timeout_secs": 1}).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("命令超时"), "{output}");
        assert!(output.contains("已超过 1 秒"), "{output}");
        assert!(output.contains("timeout_secs"), "{output}");
        assert!(output.contains("3600"), "{output}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_timeout_kills_the_whole_process_group() {
        let services = services();

        let dir = temp_dir("pgkill");
        std::fs::create_dir_all(&dir).expect("mkdir");
        let pid_file = dir.join("pid");
        let command = format!("sleep 30 & echo $! > {}; wait", pid_file.display());
        let call = ToolCall::new(
            "c1",
            "bash",
            serde_json::json!({"command": command, "timeout_secs": 1}).to_string(),
        );
        let output = execute(&call, &services).await;
        assert!(output.contains("命令超时"), "{output}");

        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("pid file")
            .trim()
            .parse()
            .expect("pid");
        let mut alive = true;
        for _ in 0..40 {
            let status = tokio::process::Command::new("/bin/kill")
                .arg("-0")
                .arg(pid.to_string())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .await;
            alive = status.is_ok_and(|status| status.success());
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!alive, "background process {pid} survived the timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
