//! Sandboxes for programs that Rizy did not write (FR-6).
//!
//! The one absolute rule: if a sandbox cannot start, the program does not run. Nothing here falls
//! back to running it unprotected. See `docs/adr/0008-sandboxes.md`.

#[cfg(target_os = "linux")]
mod address;
#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, reason = "no sandbox there yet")
)]
mod credentials;
#[cfg(target_os = "linux")]
mod fence;
#[cfg(target_os = "linux")]
#[allow(dead_code, reason = "the other side uses the rest")]
mod frame;
#[cfg(target_os = "linux")]
mod gate;
#[cfg(target_os = "linux")]
mod grants;
// It is a program of its own, which the build script makes. Here it is only tested.
#[cfg(all(test, target_os = "linux"))]
mod guest;
#[cfg(target_os = "linux")]
mod machine;
#[cfg(target_os = "linux")]
mod network;
#[cfg(target_os = "linux")]
mod process;
mod sandbox;
#[cfg(target_os = "linux")]
mod syscalls;
mod trust;
#[cfg(target_os = "linux")]
mod way_out;

pub use credentials::{Credentials, CredentialsError};
#[cfg(target_os = "linux")]
pub use fence::Fence;
#[cfg(target_os = "linux")]
pub use gate::Gate;
pub use harness_types::{Command, Ended};
#[cfg(target_os = "linux")]
pub use machine::{MachineFile, MachineFiles, MicroVm};
#[cfg(target_os = "linux")]
pub use network::{Network, Outside};
#[cfg(target_os = "linux")]
pub use process::{Limits, ProcessSandbox};
pub use sandbox::{
    AuditLog, BoxFuture, FenceError, Folder, Outbound, Recorder, Sandbox, SandboxError, Tier,
    Watcher,
};
pub use trust::{Item, Kind, Project, TrustError, TrustStore, Trusted};
#[cfg(target_os = "linux")]
pub use way_out::open_way_out;
