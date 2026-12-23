use crate::BoxFuture;
use harness_types::{Command, Ended};
use std::fs::File;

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

/// A file could not be used, because it is off limits or for an ordinary reason.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoAccess(pub String);

/// Reaches files in the agent's folder and nowhere else. The core provides this as well.
pub trait ReachFiles: Send + Sync {
    /// Opens a file for reading.
    ///
    /// # Errors
    /// Returns [`NoAccess`] with a reason that the model can be told.
    fn open(&self, path: &str) -> Result<File, NoAccess>;

    /// Creates a file or replaces all of its content, in one step.
    ///
    /// # Errors
    /// Returns [`NoAccess`] with a reason that the model can be told.
    fn replace(&self, path: &str, content: &[u8]) -> Result<(), NoAccess>;
}
