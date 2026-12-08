//! Tool execution for one sub-agent round.
//!
//! A sub-agent used to run the calls of a round one after another. It now uses
//! the same access-aware scheduler as the main agent ([`crate::tool_schedule`]
//! over `crate::tools::plan`): independent calls overlap, calls that touch the
//! same path or shared store take turns, and a shell command still runs alone.
//! The child has no streaming model request in flight, so all calls of a round
//! are known before the first one starts.
//!
//! Results are returned in model order regardless of completion order: the
//! caller pairs them with the assistant `tool_use` blocks by position.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures_util::FutureExt;
use harness_llm::{LlmClient, ToolCall};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::agent::{run_tool_call, AgentEvent, LoopOptions};
use crate::permissions::{self, PermissionGate};
use crate::tool_schedule::ToolSchedule;
use crate::tools;

/// Everything one child round needs to run its calls.
pub(crate) struct ChildToolCtx<'a> {
    pub(crate) client: &'a LlmClient,
    pub(crate) tx: &'a mpsc::Sender<AgentEvent>,
    pub(crate) gate: &'a Arc<PermissionGate>,
    pub(crate) options: &'a LoopOptions,
    pub(crate) child_id: &'a str,
    pub(crate) calls: &'a [ToolCall],
}

/// Run every call of one child round and return the outputs in call order.
pub(crate) async fn run_child_tools(ctx: &ChildToolCtx<'_>) -> Vec<String> {
    let mut outputs: Vec<Option<String>> = vec![None; ctx.calls.len()];
    let mut schedule = ToolSchedule::default();
    let mut running: JoinSet<(usize, String)> = JoinSet::new();
    let mut ready = Vec::new();
    for (index, call) in ctx.calls.iter().enumerate() {
        let mcp_read_only = ctx.options.services.mcp.is_read_only_tool(&call.name);
        ready.extend(schedule.enqueue(index, tools::plan::plan(call, mcp_read_only)));
    }
    start_child_tools(ctx, ready, &mut running).await;
    while let Some(result) = running.join_next().await {
        let Ok((index, output)) = result else {
            // Only an aborted task (a dropped round) loses its index; the
            // remaining calls fall back to the "no result" text below.
            break;
        };
        outputs[index] = Some(output);
        let ready = schedule.finished(index);
        start_child_tools(ctx, ready, &mut running).await;
    }
    ctx.calls
        .iter()
        .enumerate()
        .map(|(index, _)| {
            outputs[index]
                .take()
                .unwrap_or_else(|| "工具未返回结果".to_string())
        })
        .collect()
}

/// Announce and spawn the child calls the scheduler just released.
async fn start_child_tools(
    ctx: &ChildToolCtx<'_>,
    ready: Vec<usize>,
    running: &mut JoinSet<(usize, String)>,
) {
    for index in ready {
        let call = ctx.calls[index].clone();
        let line = format!("工具：{} {}", call.name, permissions::summarize(&call));
        if ctx
            .tx
            .send(AgentEvent::SubagentNote {
                id: ctx.child_id.to_string(),
                line,
            })
            .await
            .is_err()
        {
            return;
        }
        let client = ctx.client.clone();
        let tx = ctx.tx.clone();
        let gate = ctx.gate.clone();
        let options = ctx.options.clone();
        running.spawn(async move {
            let output = if call.name == "subagent" {
                "子代理不能再创建子代理（最多一层）。请直接完成当前任务，把结论写进报告。"
                    .to_string()
            } else {
                // A panic must not lose this call's result.
                AssertUnwindSafe(run_tool_call(&client, &tx, &gate, &options, &call))
                    .catch_unwind()
                    .await
                    .unwrap_or_else(|_| "工具执行异常（内部错误）".to_string())
            };
            (index, output)
        });
    }
}
