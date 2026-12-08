//! Turning a tool call into the access set the scheduler needs.
//!
//! A call may run while another is in flight unless they conflict: two reads
//! never do, a read and a write on the same path do, and a call that owns the
//! whole machine (a shell command) conflicts with everything. The registry
//! says *what kind* of state a tool touches; this module resolves the concrete
//! paths and keys from the call arguments.
//!
//! The point is to let independent work overlap without guessing: two writes
//! to different files can run together, a write and a read of the same file
//! cannot, and `bash` still runs alone.

use std::path::{Component, Path, PathBuf};

use harness_llm::ToolCall;

use crate::tools::registry::{self, Access};

/// One piece of state a call touches.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Resource {
    /// A path, absolute and lexically normalised.
    Path(PathBuf),
    /// A shared in-process store (`tasks`, `memory`, `subagents`, `skills`).
    Key(&'static str),
}

/// The state one call reads and writes.
#[derive(Clone, Debug, Default)]
pub(crate) struct Step {
    /// Owns the machine or the run: conflicts with everything.
    pub exclusive: bool,
    pub reads: Vec<Resource>,
    pub writes: Vec<Resource>,
}

impl Step {
    pub(crate) fn exclusive() -> Self {
        Self {
            exclusive: true,
            ..Self::default()
        }
    }

    /// Whether two calls may be in flight at the same time.
    ///
    /// Reads never conflict with each other; a write conflicts with any access
    /// to the same state; an exclusive call conflicts with everything.
    pub(crate) fn can_overlap(&self, other: &Self) -> bool {
        if self.exclusive || other.exclusive {
            return false;
        }
        let a_writes_b = self.writes.iter().any(|write| {
            other
                .reads
                .iter()
                .chain(other.writes.iter())
                .any(|state| conflict(write, state))
        });
        let b_writes_a = other
            .writes
            .iter()
            .any(|write| self.reads.iter().any(|state| conflict(write, state)));
        !a_writes_b && !b_writes_a
    }
}

/// Whether one call's write conflicts with another access to `state`.
fn conflict(write: &Resource, state: &Resource) -> bool {
    match (write, state) {
        (Resource::Path(write), Resource::Path(state)) => {
            // A write to a directory conflicts with reads inside it, so compare
            // with prefix semantics instead of equality.
            write == state || write.starts_with(state) || state.starts_with(write)
        }
        (Resource::Key(write), Resource::Key(state)) => write == state,
        _ => false,
    }
}

/// Classify one call. Unknown tools (plugins) are treated as exclusive: their
/// side effects are not known here.
pub(crate) fn plan(call: &ToolCall, mcp_read_only: bool) -> Step {
    if crate::mcp::is_tool_name(&call.name) {
        // A remote tool does whatever its server does; only a server-declared
        // read-only hint — asked of the hub that owns it — makes it safe to
        // overlap.
        return if mcp_read_only {
            Step {
                reads: vec![Resource::Key("mcp")],
                ..Step::default()
            }
        } else {
            Step::exclusive()
        };
    }
    let Some(spec) = registry::spec_of(&call.name) else {
        return Step::exclusive();
    };
    let Some(argument) = path_argument(&call.arguments, spec.access) else {
        return match spec.access {
            // A path tool without a usable path is malformed: run it alone so a
            // failing call cannot race a real one.
            Access::ReadPath(_) | Access::WritePath(_) => Step::exclusive(),
            Access::ReadKey(key) => Step {
                reads: vec![Resource::Key(key)],
                ..Step::default()
            },
            Access::WriteKey(key) => Step {
                writes: vec![Resource::Key(key)],
                ..Step::default()
            },
            Access::Standalone => Step::default(),
            Access::Exclusive => Step::exclusive(),
        };
    };
    let path = normalize(&argument);
    match spec.access {
        Access::ReadPath(_) => Step {
            reads: vec![Resource::Path(path)],
            ..Step::default()
        },
        Access::WritePath(_) => Step {
            writes: vec![Resource::Path(path)],
            ..Step::default()
        },
        Access::ReadKey(key) => Step {
            reads: vec![Resource::Key(key)],
            ..Step::default()
        },
        Access::WriteKey(key) => Step {
            writes: vec![Resource::Key(key)],
            ..Step::default()
        },
        Access::Standalone => Step::default(),
        Access::Exclusive => Step::exclusive(),
    }
}

/// The path named by the access rule, if the call carries one.
fn path_argument(arguments: &str, access: Access) -> Option<String> {
    let name = match access {
        Access::ReadPath(name) | Access::WritePath(name) => name,
        _ => return None,
    };
    let value: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let raw = value.get(name)?.as_str()?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// Make a path absolute and resolve `.` / `..` without touching the filesystem.
///
/// Symlinks are deliberately not resolved: two names for the same file are
/// rare in one model turn, while a stat per call would make planning slower
/// than the conflict it prevents.
pub(crate) fn normalize(raw: &str) -> PathBuf {
    let path = Path::new(raw);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall::new("call_1", name, arguments.to_string())
    }

    #[test]
    fn reads_never_conflict_with_each_other() {
        let a = plan(&call("read", json!({ "path": "docs/a.md" })), false);
        let b = plan(&call("read", json!({ "path": "docs/a.md" })), false);
        assert!(a.can_overlap(&b), "two reads of one file may overlap");
        assert!(b.can_overlap(&a));
    }

    #[test]
    fn writes_to_different_paths_overlap() {
        let a = plan(&call("write", json!({ "path": "docs/a.md" })), false);
        let b = plan(&call("write", json!({ "path": "docs/b.md" })), false);
        assert!(a.can_overlap(&b), "independent files are independent work");
    }

    #[test]
    fn writes_to_the_same_path_serialise() {
        let a = plan(&call("write", json!({ "path": "docs/a.md" })), false);
        let b = plan(&call("write", json!({ "path": "./docs/a.md" })), false);
        assert!(!a.can_overlap(&b), "normalisation must catch the alias");
    }

    #[test]
    fn a_write_blocks_a_read_of_the_same_file() {
        let write = plan(&call("write", json!({ "path": "docs/a.md" })), false);
        let read = plan(&call("read", json!({ "path": "docs/a.md" })), false);
        assert!(!write.can_overlap(&read));
        assert!(!read.can_overlap(&write));
    }

    #[test]
    fn a_write_inside_a_directory_blocks_grep_of_it() {
        let write = plan(&call("write", json!({ "path": "docs/sub/a.md" })), false);
        let grep = plan(
            &call("grep", json!({ "path": "docs", "pattern": "x" })),
            false,
        );
        assert!(
            !write.can_overlap(&grep),
            "a write below a grepped directory is a conflict"
        );
    }

    #[test]
    fn shells_are_exclusive() {
        let bash = plan(&call("bash", json!({ "command": "make" })), false);
        let read = plan(&call("read", json!({ "path": "docs/a.md" })), false);
        assert!(!bash.can_overlap(&read));
        assert!(!bash.can_overlap(&bash));
    }

    #[test]
    fn network_reads_overlap() {
        let a = plan(
            &call("web_fetch", json!({ "url": "https://a.example" })),
            false,
        );
        let b = plan(&call("web_search", json!({ "query": "x" })), false);
        assert!(a.can_overlap(&b));
    }

    #[test]
    fn a_shared_store_write_blocks_its_reads() {
        let save = plan(&call("memory_save", json!({ "content": "x" })), false);
        let search = plan(&call("memory_search", json!({ "query": "x" })), false);
        assert!(!save.can_overlap(&search));
        assert!(save.can_overlap(&plan(&call("task_list", json!({})), false)));
    }

    #[test]
    fn a_malformed_path_call_runs_alone() {
        let broken = plan(&call("write", json!({})), false);
        let read = plan(&call("read", json!({ "path": "docs/a.md" })), false);
        assert!(broken.exclusive, "{broken:?}");
        assert!(!broken.can_overlap(&read));
    }

    #[test]
    fn unknown_tools_are_exclusive() {
        let unknown = plan(&ToolCall::new("c", "plugin__deploy", "{}"), false);
        assert!(unknown.exclusive);
    }
}
