use crate::BoxFuture;
use harness_types::{Command, Ended};

/// The command did not run in the way it should: its sandbox could not start or was stopped, or
/// the call is over.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotRun(pub String);

/// Runs commands in a sandbox. This crate may not know the sandboxes, so the core provides this
/// (see `docs/adr/0001-layering.md`).
pub trait RunCommand: Send + Sync {
    /// Runs a command and waits for it. A command that fails is not an error.
    fn run(&self, command: Command) -> BoxFuture<'_, Result<Ended, NotRun>>;
}
