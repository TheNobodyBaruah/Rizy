//! Sandboxes for programs that Rizy did not write (FR-6).
//!
//! The one absolute rule: if a sandbox cannot start, the program does not run. Nothing here falls
//! back to running it unprotected. See `docs/adr/0008-sandboxes.md`.

#[cfg(target_os = "linux")]
mod grants;
#[cfg(target_os = "linux")]
mod process;
mod sandbox;
#[cfg(target_os = "linux")]
mod syscalls;

pub use harness_types::{Command, Ended};
#[cfg(target_os = "linux")]
pub use process::{Limits, ProcessSandbox};
pub use sandbox::{AuditLog, BoxFuture, Sandbox, SandboxError, Tier};
