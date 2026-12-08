//! Application layer: everything between the front-ends and the features.
//!
//! `tui` and `plain` only talk to this module, `agent` and the shared types;
//! feature modules (skills, mcp, plugins, tasks, memory, hooks, trust) expose
//! their commands and tool registration here instead of being reached directly
//! from the UI.

pub(crate) mod agent_events;
pub mod commands;
pub mod extensions;
pub mod memory;
pub mod services;
pub mod session;
pub(crate) mod session_archive;
pub mod skills;
pub(crate) mod tool_pairing;
pub mod trust;

pub use services::Services;
pub use session::{SessionEvent, SessionRuntime};

use harness_llm::TokenUsage;

/// Merge a later provider report into the session totals.
///
/// Provider usage is incremental and may omit a side; the previous number is
/// kept so an event without `output_tokens` cannot erase an earlier report.
pub fn merge_usage(previous: Option<TokenUsage>, value: TokenUsage) -> TokenUsage {
    match previous {
        Some(previous) => TokenUsage {
            input_tokens: value.input_tokens.or(previous.input_tokens),
            output_tokens: value.output_tokens.or(previous.output_tokens),
        },
        None => value,
    }
}
