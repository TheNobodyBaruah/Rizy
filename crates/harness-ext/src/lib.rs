//! Tools, plugins, MCP and skills (FR-8).

mod runner;
mod tool;

/// What a tool can ask to have run.
pub use harness_types::{Command, Ended};
pub use runner::{NoAccess, NotRun, ReachFiles, RunCommand};
pub use tool::{Artefact, BoxFuture, Decision, Progress, Tool, ToolContext, ToolFault, ToolOutput};
