//! The single declaration point of every built-in tool.
//!
//! Before this module a tool's name was repeated in `definitions` (schema),
//! `execute_with` (dispatch), `tools::plan` (scheduling) and
//! `permissions::risk` (gate). Adding or renaming a tool meant touching all of
//! them, and forgetting one produced a silently mis-gated tool. [`SPECS`] lists
//! each tool once with its risk and scheduling rule; the dispatch matches on
//! [`ToolName`], so the compiler notices a tool that is declared but not run.

use crate::permissions::Risk;

/// How a call touches shared state, which decides what may run at the same
/// time. Paths come from the call arguments; stores are process-wide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Access {
    /// Reads the path named by this argument.
    ReadPath(&'static str),
    /// Writes the path named by this argument.
    WritePath(&'static str),
    /// Reads a shared in-process store.
    ReadKey(&'static str),
    /// Mutates a shared in-process store.
    WriteKey(&'static str),
    /// Touches nothing shared (network, or a read of an isolated resource);
    /// may overlap with any non-exclusive call.
    Standalone,
    /// Owns the machine or the run: never overlaps with anything.
    Exclusive,
}

/// Every built-in tool, as a value the dispatch can match on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolName {
    Bash,
    Pwsh,
    Read,
    Write,
    Edit,
    Grep,
    WebFetch,
    WebSearch,
    TaskOutput,
    TaskStop,
    TaskList,
    ShellOpen,
    ShellSend,
    ShellRead,
    ShellClose,
    ShellList,
    MemorySave,
    MemorySearch,
    MemoryRemove,
    Subagent,
    SubagentStatus,
    SubagentResult,
    SubagentCancel,
    Skill,
    SkillInstall,
}

/// One tool: its wire name, its gate risk and the state it touches.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Spec {
    pub name: &'static str,
    pub tool: ToolName,
    pub risk: Risk,
    /// What the call reads and writes; the scheduler derives overlap from it.
    pub access: Access,
}

const fn spec(name: &'static str, tool: ToolName, risk: Risk, access: Access) -> Spec {
    Spec {
        name,
        tool,
        risk,
        access,
    }
}

/// All built-in tools, in the order they are advertised.
pub(crate) const SPECS: &[Spec] = &[
    // Shells own the machine: never overlap.
    spec("bash", ToolName::Bash, Risk::Exec, Access::Exclusive),
    spec("pwsh", ToolName::Pwsh, Risk::Exec, Access::Exclusive),
    // Files: reads overlap, writes only with calls on other paths.
    spec(
        "read",
        ToolName::Read,
        Risk::ReadOnly,
        Access::ReadPath("path"),
    ),
    spec(
        "write",
        ToolName::Write,
        Risk::Write,
        Access::WritePath("path"),
    ),
    spec(
        "edit",
        ToolName::Edit,
        Risk::Write,
        Access::WritePath("path"),
    ),
    spec(
        "grep",
        ToolName::Grep,
        Risk::ReadOnly,
        Access::ReadPath("path"),
    ),
    // Network reads touch no local state.
    spec(
        "web_fetch",
        ToolName::WebFetch,
        Risk::ReadOnly,
        Access::Standalone,
    ),
    spec(
        "web_search",
        ToolName::WebSearch,
        Risk::ReadOnly,
        Access::Standalone,
    ),
    // Background tasks and PTY sessions share one registry.
    spec(
        "task_output",
        ToolName::TaskOutput,
        Risk::ReadOnly,
        Access::ReadKey("tasks"),
    ),
    spec(
        "task_stop",
        ToolName::TaskStop,
        Risk::Exec,
        Access::WriteKey("tasks"),
    ),
    spec(
        "task_list",
        ToolName::TaskList,
        Risk::ReadOnly,
        Access::ReadKey("tasks"),
    ),
    spec(
        "shell_open",
        ToolName::ShellOpen,
        Risk::Exec,
        Access::WriteKey("tasks"),
    ),
    spec(
        "shell_send",
        ToolName::ShellSend,
        Risk::Exec,
        Access::WriteKey("tasks"),
    ),
    spec(
        "shell_read",
        ToolName::ShellRead,
        Risk::ReadOnly,
        Access::ReadKey("tasks"),
    ),
    spec(
        "shell_close",
        ToolName::ShellClose,
        Risk::Exec,
        Access::WriteKey("tasks"),
    ),
    spec(
        "shell_list",
        ToolName::ShellList,
        Risk::ReadOnly,
        Access::ReadKey("tasks"),
    ),
    // Cross-session memory is one shared store.
    spec(
        "memory_save",
        ToolName::MemorySave,
        Risk::Write,
        Access::WriteKey("memory"),
    ),
    spec(
        "memory_search",
        ToolName::MemorySearch,
        Risk::ReadOnly,
        Access::ReadKey("memory"),
    ),
    spec(
        "memory_remove",
        ToolName::MemoryRemove,
        Risk::Write,
        Access::WriteKey("memory"),
    ),
    // Sub-agents: dispatching one owns the run (events, child pool); the
    // status/result/cancel tools only touch the pool.
    spec(
        "subagent",
        ToolName::Subagent,
        Risk::ReadOnly,
        Access::Exclusive,
    ),
    spec(
        "subagent_status",
        ToolName::SubagentStatus,
        Risk::ReadOnly,
        Access::ReadKey("subagents"),
    ),
    spec(
        "subagent_result",
        ToolName::SubagentResult,
        Risk::ReadOnly,
        Access::ReadKey("subagents"),
    ),
    spec(
        "subagent_cancel",
        ToolName::SubagentCancel,
        Risk::Exec,
        Access::WriteKey("subagents"),
    ),
    // Skills share the active-skill registry and its files.
    spec(
        "skill",
        ToolName::Skill,
        Risk::ReadOnly,
        Access::WriteKey("skills"),
    ),
    spec(
        "skill_install",
        ToolName::SkillInstall,
        Risk::Write,
        Access::WriteKey("skills"),
    ),
];

/// The spec of one tool by wire name.
pub(crate) fn spec_of(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|spec| spec.name == name)
}

/// Tools the agent loop handles itself (they need the run context).
#[cfg(test)]
pub(crate) fn handled_in_loop(tool: ToolName) -> bool {
    matches!(
        tool,
        ToolName::Subagent | ToolName::Skill | ToolName::SkillInstall
    )
}

/// Every advertised built-in tool name (tests and the registry guard).
#[cfg(test)]
pub(crate) fn names() -> impl Iterator<Item = &'static str> {
    SPECS.iter().map(|spec| spec.name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_spec_is_unique_and_named() {
        let mut names = HashSet::new();
        let mut tools = HashSet::new();
        for spec in SPECS {
            assert!(names.insert(spec.name), "duplicate tool name {}", spec.name);
            assert!(
                tools.insert(format!("{:?}", spec.tool)),
                "duplicate ToolName for {}",
                spec.name
            );
            assert!(spec.name.is_ascii(), "tool names stay ASCII: {}", spec.name);
        }
        assert_eq!(SPECS.len(), 25, "update this count with the tool list");
    }

    #[test]
    fn the_advertised_tools_are_all_declared_here() {
        let services = crate::app::Services::empty();
        let declared: HashSet<&str> = names().collect();
        for definition in crate::tools::definitions(&services) {
            // MCP servers and plugins contribute tools at runtime.
            if definition.name.starts_with("mcp__") || definition.name.starts_with("plugin__") {
                continue;
            }
            if crate::mcp::is_control_tool(&definition.name) {
                continue;
            }
            assert!(
                declared.contains(definition.name.as_str()),
                "{} is advertised but missing from SPECS",
                definition.name
            );
        }
    }

    #[test]
    fn every_tool_declares_how_it_accesses_state() {
        for spec in SPECS {
            if spec.risk == Risk::ReadOnly && !handled_in_loop(spec.tool) {
                assert!(
                    !matches!(spec.access, Access::WritePath(_) | Access::WriteKey(_)),
                    "{} is read-only but declares a write",
                    spec.name
                );
            }
            // A write must name the state it changes, so the scheduler can
            // serialise the conflicting calls.
            if matches!(spec.risk, Risk::Write) {
                assert!(
                    matches!(
                        spec.access,
                        Access::WritePath(_)
                            | Access::WriteKey(_)
                            | Access::ReadPath(_)
                            | Access::ReadKey(_)
                            | Access::Exclusive
                    ),
                    "{} writes but declares no state",
                    spec.name
                );
            }
        }
    }
}
