//! Duckweed engine.
//!
//! Front-ends (the terminal UI today, the web UI later) sit at the same layer:
//! both depend on this crate and neither contains session, permission, or tool
//! logic. This crate depends on no front-end.

pub mod agent;
pub mod agent_child;
pub mod agent_tools;
pub mod app;
pub mod auto_memory;
pub mod bootstrap;
pub mod compact;
pub mod config_file;
pub mod hooks;
pub mod mcp;
pub mod memory;
pub mod notices;
pub mod permissions;
pub mod plugins;
pub mod prompt;
pub mod session;
pub mod skills;
pub mod subagent;
pub mod tasks;
pub mod tool_schedule;
pub mod tools;
pub mod trust;
