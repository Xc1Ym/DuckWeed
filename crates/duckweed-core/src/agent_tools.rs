//! Running the tools one agent round asked for.
//!
//! A round streams model output and starts each call as soon as its arguments
//! are final; this module owns what happens next: the permission gate, the
//! dispatch to a built-in, MCP or plugin tool, the synthetic result for a call
//! that never finished, and the refusal text a skill's `disallowed-tools`
//! produces. The loop itself (round budget, stop hooks, steering) stays in
//! [`crate::agent`].

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::FutureExt;
use harness_llm::{LlmClient, ToolCall};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::agent::{emit, AgentEvent, LoopOptions, ToolCtx};
use crate::permissions::{PermissionChoice, PermissionGate, Verdict};
use crate::tool_schedule::ToolSchedule;
use crate::tools;

/// Announce and spawn every call the scheduler just released.
pub(crate) async fn start_tools(
    ctx: &ToolCtx<'_>,
    ready: Vec<usize>,
    calls: &[ToolCall],
    running: &mut JoinSet<(usize, String, Duration)>,
) -> Result<(), String> {
    for index in ready {
        let call = &calls[index];
        if ctx.emit_ui && !emit(ctx.tx, AgentEvent::ToolStarted(call.clone())).await {
            return Err("界面已关闭".to_string());
        }
        let client = ctx.client.clone();
        let tx = ctx.tx.clone();
        let gate = ctx.gate.clone();
        let options = ctx.options.clone();
        let call = call.clone();
        running.spawn(async move {
            let started = Instant::now();
            // A panic inside one tool must not lose its tool_result and leave
            // the protocol unpaired.
            let output = AssertUnwindSafe(run_owned_tool_call(client, tx, gate, options, call))
                .catch_unwind()
                .await
                .unwrap_or_else(|_| "工具执行异常（内部错误）".to_string());
            (index, output, started.elapsed())
        });
    }
    Ok(())
}

/// Record one finished tool, report it to the UI and start what it unblocks.
pub(crate) async fn complete_tool(
    ctx: &ToolCtx<'_>,
    result: Result<(usize, String, Duration), tokio::task::JoinError>,
    calls: &[ToolCall],
    outputs: &mut [Option<(String, Duration)>],
    schedule: &mut ToolSchedule,
    running: &mut JoinSet<(usize, String, Duration)>,
) -> Result<(), String> {
    let (index, output, elapsed) = result.map_err(|error| format!("工具任务异常：{error}"))?;
    let call = &calls[index];
    if ctx.emit_ui
        && !emit(
            ctx.tx,
            AgentEvent::ToolFinished {
                id: call.id.clone(),
                name: call.name.clone(),
                output: output.clone(),
                elapsed,
            },
        )
        .await
    {
        return Err("界面已关闭".to_string());
    }
    outputs[index] = Some((output, elapsed));
    let ready = schedule.finished(index);
    start_tools(ctx, ready, calls, running).await
}

/// Close the tool side of a round that failed mid-stream.
///
/// Calls that already finished keep their real output; everything still
/// running (or never started) gets an explicit "not finished" result, so the
/// assistant `tool_use` blocks are still paired and the work that did happen
/// stays in the conversation.
pub(crate) async fn seal_failed_tools(
    ctx: &ToolCtx<'_>,
    calls: &[ToolCall],
    outputs: &mut [Option<(String, Duration)>],
    running: &mut JoinSet<(usize, String, Duration)>,
    elapsed: Duration,
) -> Vec<(String, Duration)> {
    while let Some(result) = running.try_join_next() {
        if let Ok((index, output, tool_elapsed)) = result {
            outputs[index] = Some((output.clone(), tool_elapsed));
            if ctx.emit_ui {
                let call = &calls[index];
                let _ = emit(
                    ctx.tx,
                    AgentEvent::ToolFinished {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output,
                        elapsed: tool_elapsed,
                    },
                )
                .await;
            }
        }
    }
    running.abort_all();
    for (index, call) in calls.iter().enumerate() {
        if outputs[index].is_some() {
            continue;
        }
        let output = "工具未完成：模型流中断".to_string();
        outputs[index] = Some((output.clone(), elapsed));
        if ctx.emit_ui {
            let _ = emit(
                ctx.tx,
                AgentEvent::ToolFinished {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output,
                    elapsed,
                },
            )
            .await;
        }
    }
    calls
        .iter()
        .enumerate()
        .map(|(index, _)| {
            outputs[index]
                .take()
                .unwrap_or_else(|| ("工具未返回结果".to_string(), Duration::ZERO))
        })
        .collect()
}

/// Run one call owned by a task: the sub-agent dispatch stays in the main loop,
/// everything else goes through the shared permission/tool path.
pub(crate) async fn run_owned_tool_call(
    client: LlmClient,
    tx: mpsc::Sender<AgentEvent>,
    gate: Arc<PermissionGate>,
    options: LoopOptions,
    call: ToolCall,
) -> String {
    if call.name == "subagent" {
        let hooks = options.services.hooks.get();
        let mut context = match hooks.pre_tool_use(&call, options.label.as_deref()).await {
            crate::hooks::HookOutcome::Block { reason } => return format!("钩子拒绝：{reason}"),
            crate::hooks::HookOutcome::Continue { context } => context,
        };
        let output = match authorize(
            &client,
            &tx,
            &gate,
            &options,
            &call,
            options.label.as_deref(),
        )
        .await
        {
            Authorization::Refused(reason) => format!("权限拒绝：{reason}"),
            _ => {
                if crate::subagent::wants_wait(&call.arguments) {
                    crate::subagent::run_batch(
                        &client,
                        &gate,
                        &tx,
                        &call.arguments,
                        &options.services,
                    )
                    .await
                } else {
                    crate::subagent::run_batch_async(
                        &client,
                        &gate,
                        &tx,
                        &call.arguments,
                        &options.services,
                    )
                    .await
                }
            }
        };
        if let Some(extra) = hooks
            .post_tool_use(
                &call,
                &output,
                looks_failed(&output),
                options.label.as_deref(),
            )
            .await
        {
            context = Some(match context {
                Some(context) => format!("{context}\n{extra}"),
                None => extra,
            });
        }
        match context {
            Some(context) => format!("【Hooks】{context}\n\n{output}"),
            None => output,
        }
    } else {
        run_tool_call(&client, &tx, &gate, &options, &call).await
    }
}

/// Tool rule from the active skill, if one is loaded.
fn active_tool_rule(skills: &Arc<Mutex<crate::skills::SkillRegistry>>, tool: &str) -> Option<bool> {
    skills
        .lock()
        .ok()
        .and_then(|registry| registry.active_tool_rule(tool))
}

/// Who let a call through.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Authorization {
    /// The permission layer allowed it outright.
    Auto,
    /// The user approved it in the approval panel; this is the only path that
    /// may delete files.
    ByUser,
    Refused(String),
}

impl Authorization {
    fn user_approved(&self) -> bool {
        matches!(self, Self::ByUser)
    }

    fn refusal(self) -> Option<String> {
        match self {
            Self::Refused(reason) => Some(reason),
            _ => None,
        }
    }
}

/// Authorize and run one ordinary tool call.
async fn execute_tool(
    client: &LlmClient,
    tx: &mpsc::Sender<AgentEvent>,
    gate: &PermissionGate,
    options: &LoopOptions,
    call: &ToolCall,
    agent: Option<&str>,
) -> String {
    let authorization = authorize(client, tx, gate, options, call, agent).await;
    let allow_deletion = authorization.user_approved();
    match authorization.refusal() {
        Some(reason) => format!("权限拒绝：{reason}"),
        None => tools::execute_with(call, allow_deletion, &options.services).await,
    }
}

/// Authorize and run one tool call that is not `subagent`.
///
/// Both loops share this so an ordinary tool, a skill tool and an MCP tool go
/// through exactly the same permission and skill rules. `subagent` stays in the
/// callers: letting this function await the batch runner would make the two
/// loops await each other, and a recursive future cannot be proven `Send`.
pub(crate) async fn run_tool_call(
    client: &LlmClient,
    tx: &mpsc::Sender<AgentEvent>,
    gate: &Arc<PermissionGate>,
    options: &LoopOptions,
    call: &ToolCall,
) -> String {
    let hooks = options.services.hooks.get();
    let mut context = match hooks.pre_tool_use(call, options.label.as_deref()).await {
        crate::hooks::HookOutcome::Block { reason } => {
            return format!("钩子拒绝：{reason}");
        }
        crate::hooks::HookOutcome::Continue { context } => context,
    };
    let output = dispatch_tool(client, tx, gate, options, call).await;
    if let Some(extra) = hooks
        .post_tool_use(
            call,
            &output,
            looks_failed(&output),
            options.label.as_deref(),
        )
        .await
    {
        context = Some(match context {
            Some(context) => format!("{context}\n{extra}"),
            None => extra,
        });
    }
    match context {
        Some(context) => format!("【Hooks】{context}\n\n{output}"),
        None => output,
    }
}

/// Heuristic: did a tool return an error message instead of a result?
fn looks_failed(output: &str) -> bool {
    [
        "权限拒绝：",
        "参数错误：",
        "未知工具：",
        "未知的 MCP 工具",
        "工具执行异常",
        "工具未完成",
        "工具未返回结果",
        "命令超时：",
        "命令执行失败：",
        "读取失败：",
        "写入失败：",
        "创建目录失败：",
        "创建父目录失败：",
        "安装技能失败：",
        "MCP 工具 ",
    ]
    .iter()
    .any(|prefix| output.starts_with(prefix))
}

/// Run the tool body; hooks wrap this in [`run_tool_call`].
async fn dispatch_tool(
    client: &LlmClient,
    tx: &mpsc::Sender<AgentEvent>,
    gate: &Arc<PermissionGate>,
    options: &LoopOptions,
    call: &ToolCall,
) -> String {
    if !options.tools_enabled {
        // The model was given no tool schemas; a tool call here means it was
        // instructed by other content. Refusing keeps the boundary honest.
        return format!(
            "当前入口不接受工具调用（{}），请直接用文字回答。",
            call.name
        );
    }
    let agent = options.label.as_deref();
    match call.name.as_str() {
        "skill" => {
            let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or_default();
            let name = args
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let arguments = args
                .get("arguments")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            match options.services.skills.lock() {
                Ok(mut registry) => registry.activate(name.trim(), arguments),
                Err(_) => "技能注册表不可用".to_string(),
            }
        }
        "skill_install" => {
            let args: serde_json::Value = serde_json::from_str(&call.arguments).unwrap_or_default();
            let url = args
                .get("url")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let name = args.get("name").and_then(serde_json::Value::as_str);
            let scope = args
                .get("scope")
                .and_then(serde_json::Value::as_str)
                .and_then(crate::skills::SkillScope::parse)
                .unwrap_or(crate::skills::SkillScope::Project);
            match crate::skills::install_from_url(&options.services.skills, url, name, scope).await
            {
                Ok(message) => message,
                Err(error) => format!("安装技能失败：{error}"),
            }
        }
        // An MCP tool is remote code with an unknown effect: only a server
        // that declares `readOnlyHint` skips the permission gate, and that
        // decision lives in `permissions::risk`.
        name if crate::mcp::is_control_tool(name) => {
            match active_tool_rule(&options.services.skills, name) {
                Some(false) => blocked_by_skill(name),
                Some(true) => options
                    .services
                    .mcp
                    .call_control(call)
                    .await
                    .unwrap_or_else(|| format!("未知的 MCP 资源工具：{name}")),
                None => match authorize(client, tx, gate, options, call, agent).await {
                    Authorization::Refused(reason) => format!("权限拒绝：{reason}"),
                    _ => options
                        .services
                        .mcp
                        .call_control(call)
                        .await
                        .unwrap_or_else(|| format!("未知的 MCP 资源工具：{name}")),
                },
            }
        }
        name if crate::mcp::is_tool_name(name) => {
            match active_tool_rule(&options.services.skills, name) {
                Some(false) => blocked_by_skill(name),
                Some(true) => options.services.mcp.call(call).await,
                None => match authorize(client, tx, gate, options, call, agent).await {
                    Authorization::Refused(reason) => format!("权限拒绝：{reason}"),
                    _ => options.services.mcp.call(call).await,
                },
            }
        }
        name => match active_tool_rule(&options.services.skills, name) {
            Some(true) => tools::execute_with(call, true, &options.services).await,
            Some(false) => blocked_by_skill(name),
            None => execute_tool(client, tx, gate, options, call, agent).await,
        },
    }
}

/// Refusal text for a tool the active skill forbids.
fn blocked_by_skill(tool: &str) -> String {
    format!("当前技能禁止调用工具 `{tool}`（disallowed-tools）。请换一种做法或先加载别的技能。")
}

/// Run the permission gate for one call; `Some(reason)` means it was refused.
async fn authorize(
    client: &LlmClient,
    tx: &mpsc::Sender<AgentEvent>,
    gate: &PermissionGate,
    options: &LoopOptions,
    call: &ToolCall,
    agent: Option<&str>,
) -> Authorization {
    // Only the hub that owns the server knows whether the call is read-only;
    // the permission layer just receives the answer.
    let mcp_read_only = options.services.mcp.is_read_only_tool(&call.name);
    match gate.decide(client, call, mcp_read_only).await {
        Verdict::Allow => Authorization::Auto,
        Verdict::Deny(reason) => Authorization::Refused(reason),
        Verdict::Ask(reason) => {
            let (reply, decision) = oneshot::channel();
            if !emit(
                tx,
                AgentEvent::PermissionRequest {
                    call: call.clone(),
                    reason,
                    agent: agent.map(str::to_string),
                    reply,
                },
            )
            .await
            {
                return Authorization::Refused("请求已取消".to_string());
            }
            match decision.await {
                Ok(PermissionChoice::AllowOnce) => Authorization::ByUser,
                Ok(PermissionChoice::AllowAlways) => {
                    gate.allow_always(&call.name);
                    Authorization::ByUser
                }
                _ => Authorization::Refused("用户拒绝了该工具调用".to_string()),
            }
        }
        // `decide` resolves Review itself.
        Verdict::Review => Authorization::Refused("自动审批未返回结论".to_string()),
    }
}

/// Trim a note for the sub-agent detail view.
pub(crate) fn clip_line(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.replace('\n', " ");
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out.replace('\n', " ")
}
