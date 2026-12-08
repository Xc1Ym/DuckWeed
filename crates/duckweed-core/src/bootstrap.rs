//! One-time assembly of the extension surfaces of a session.
//!
//! Plugins, hooks, memory and the project-trust decision all read files from
//! the workspace and the home directory. They are loaded once, before the
//! first UI is drawn, so the model's system prompt and tool list are complete
//! on the first request. The composition root returns them as
//! [`crate::app::Services`] instead of installing process-wide statics, so
//! tests and `--plain` can start from [`Services::empty`] and a developer's own
//! configuration never leaks into assertions.

use std::path::Path;

use crate::app::services::Limits;
use crate::app::Services;

/// Load trust, plugins, hooks, memory, tasks and MCP for this workspace.
pub fn load(workspace: &Path, limits: Limits) -> Services {
    Services::load(workspace, &crate::mcp::home_dir(), limits)
}
