//! Translation from the agent loop's events to the events a front-end sees.
//!
//! The agent speaks [`crate::agent::AgentEvent`]; front-ends consume
//! [`crate::app::SessionEvent`]. Keeping the mapping in one place leaves
//! [`SessionRuntime`] with the run lifecycle and the event pump only, and gives
//! both front-ends exactly the same event vocabulary.

use crate::agent::AgentEvent;
use crate::app::SessionEvent;

/// Translate one agent event and report whether it ends the run.
///
/// A run ends after `History`, `Error` or `ContextOverflow`: the runtime stops
/// forwarding once the corresponding front-end event has been sent.
pub(crate) fn translate(event: AgentEvent, gen: u64) -> (SessionEvent, bool) {
    let terminal = matches!(
        event,
        AgentEvent::History(_) | AgentEvent::Error(_) | AgentEvent::ContextOverflow { .. }
    );
    let message = match event {
        AgentEvent::Delta(text) => SessionEvent::Delta { gen, text },
        AgentEvent::ThinkingFallback(fallback) => SessionEvent::ThinkingFallback { gen, fallback },
        AgentEvent::Usage(usage) => SessionEvent::Usage { gen, usage },
        AgentEvent::ToolStarted(call) => SessionEvent::ToolStarted { gen, call },
        AgentEvent::ToolFinished {
            id,
            name,
            output,
            elapsed,
        } => SessionEvent::ToolFinished {
            gen,
            id,
            name,
            output,
            elapsed,
        },
        AgentEvent::Protocol(message) => SessionEvent::Protocol { gen, message },
        AgentEvent::RoundFinished { elapsed } => SessionEvent::RoundFinished { gen, elapsed },
        AgentEvent::PermissionRequest {
            call,
            reason,
            agent,
            reply,
        } => SessionEvent::PermissionRequest {
            gen,
            call,
            reason,
            agent,
            reply,
        },
        AgentEvent::SubagentStarted {
            id,
            name,
            goal,
            index,
            total,
            commands,
        } => SessionEvent::SubagentStarted {
            gen,
            id,
            name,
            goal,
            index,
            total,
            commands,
        },
        AgentEvent::SubagentNote { id, line } => SessionEvent::SubagentNote { gen, id, line },
        AgentEvent::SubagentFinished {
            id,
            name,
            status,
            elapsed,
        } => SessionEvent::SubagentFinished {
            gen,
            id,
            name,
            status,
            elapsed,
        },
        AgentEvent::SteerConsumed { texts } => SessionEvent::SteerConsumed { gen, texts },
        AgentEvent::History(history) => SessionEvent::RunEnded { gen, history },
        AgentEvent::Error(message) => SessionEvent::Error { gen, message },
        AgentEvent::ContextOverflow { message, window } => SessionEvent::RunOverflow {
            gen,
            message,
            window,
        },
    };
    (message, terminal)
}
