//! Archive composition for `/resume`.
//!
//! The runtime owns the protocol history, the session identity, the provider
//! config and the token totals, so the composition of [`SessionData`] lives
//! here instead of in each front-end. Front-ends still decide *when* to save
//! and *how* (for example [`crate::session::save`]).

use harness_llm::{ApiFormat, Message, Reasoning, Role, ToolCall};

use crate::app::tool_pairing::pair_history;
use crate::app::SessionRuntime;
use crate::session::{SessionData, StoredMessage, StoredReasoning, StoredToolCall, StoredUsage};

/// What a front-end should persist for `/resume`.
///
/// `messages` is the protocol history rendered as stored transcript rows; a
/// front-end with a richer transcript (tool arguments, elapsed time) may
/// replace that field before writing.
pub(crate) fn snapshot(session: &SessionRuntime) -> Option<SessionData> {
    let config = session.client()?.config();
    let cwd = session.workspace_root().to_path_buf();
    // The live history may contain a committed tool call whose result event has
    // not arrived yet; a saved archive must not carry that intermediate state.
    // Repair a copy: the running conversation keeps waiting for the real result.
    let api_messages = stored_messages(&pair_history(session.history(), SNAPSHOT_REPAIR_REASON));
    Some(SessionData {
        version: crate::session::VERSION,
        id: session.session_id().to_string(),
        cwd: cwd.to_string_lossy().into_owned(),
        created_at: session.session_created_at(),
        updated_at: crate::session::now_secs(),
        format: config.api_format.as_str().to_string(),
        model: config.model.clone(),
        thinking: config.thinking.as_str().to_string(),
        messages: api_messages.clone(),
        api_messages,
        usage: StoredUsage {
            input_tokens: session.usage().input_tokens,
            output_tokens: session.usage().output_tokens,
        },
        context_window: session.context_window(),
    })
}

/// Why a tool result was synthesised while saving a session.
const SNAPSHOT_REPAIR_REASON: &str = "会话已保存";

/// Why a tool result was synthesised while reading an old archive.
const RESTORE_REPAIR_REASON: &str = "会话已恢复";

fn stored_messages(history: &[Message]) -> Vec<StoredMessage> {
    history
        .iter()
        .map(|message| StoredMessage {
            role: message.role.as_str().to_string(),
            content: message.content.clone(),
            tool_calls: message
                .tool_calls
                .iter()
                .map(|call| StoredToolCall {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })
                .collect(),
            tool_call_id: message.tool_call_id.clone(),
            tool: None,
            reasoning: message.reasoning.iter().map(stored_reasoning).collect(),
        })
        .collect()
}

/// Restore `data` into `session` (see [`SessionRuntime::restore_archive`]).
pub(crate) fn restore(session: &mut SessionRuntime, data: &SessionData) {
    if let Some(window) = data.context_window {
        if session.current_model() == Some(data.model.as_str()) {
            session.learn_context_window(window);
        }
    }
    let history = history_from_archive(data);
    session.restore_session(data.id.clone(), data.created_at, data.usage, history);
}

/// Convert one archived message back to the protocol history.
///
/// The mapping lives next to [`snapshot`] so the two directions cannot drift:
/// a session written by this crate (or by an older one) is read the same way by
/// every front-end.
pub(crate) fn message_from_stored(stored: &StoredMessage) -> Message {
    let role = match stored.role.as_str() {
        "system" => Role::System,
        "assistant" => Role::Assistant,
        "tool" => Role::Tool,
        _ => Role::User,
    };
    let mut message = Message::new(role, stored.content.clone());
    message.tool_calls = stored
        .tool_calls
        .iter()
        .map(|call| ToolCall::new(call.id.clone(), call.name.clone(), call.arguments.clone()))
        .collect();
    message.tool_call_id = stored.tool_call_id.clone();
    message.reasoning = stored
        .reasoning
        .iter()
        .filter_map(reasoning_from_stored)
        .collect();
    message
}

/// Convert the archived protocol history and repair it for replay.
pub(crate) fn history_from_archive(data: &SessionData) -> Vec<Message> {
    let history: Vec<Message> = data.api_messages.iter().map(message_from_stored).collect();
    // Archives written before the pairing guarantee may carry a tool call
    // without its result, or a synthetic result appended at the very end;
    // replaying them would be rejected by strict providers. Repairing by round
    // moves those trailing results back next to their calls.
    pair_history(&history, RESTORE_REPAIR_REASON)
}

/// Restore one persisted reasoning block; a session written by a newer build
/// with an unknown wire format is skipped instead of guessing.
fn reasoning_from_stored(block: &StoredReasoning) -> Option<Reasoning> {
    let format = ApiFormat::parse(&block.format)?;
    let mut reasoning = Reasoning::new(format, block.text.clone());
    reasoning.signature = block.signature.clone().filter(|value| !value.is_empty());
    reasoning.id = block.id.clone();
    reasoning.redacted = block.redacted;
    Some(reasoning)
}

fn stored_reasoning(block: &harness_llm::Reasoning) -> StoredReasoning {
    StoredReasoning {
        text: block.text.clone(),
        signature: block.signature.clone(),
        id: block.id.clone(),
        format: block.format.as_str().to_string(),
        redacted: block.redacted,
    }
}
