//! The job contract and compute backends (FR-7).
//!
//! Whoever needs something heavy submits a [`JobSpec`] and gets an identifier back. [`Jobs`] writes
//! the job down, has a [`Backend`] run it, and brings the results into the content store. Where that
//! is follows from the settings, never from the job. See `docs/adr/0009-jobs.md`.

mod approval;
mod backend;
#[cfg(target_os = "linux")]
mod colab;
mod jobs;
#[cfg(target_os = "linux")]
mod local;
mod spec;

pub use approval::{Approver, AskAbove, DecideError, Expense, Price, Question};
pub use backend::{Backend, BackendError, Finished, Launch, LaunchId, Look, State};
#[cfg(target_os = "linux")]
pub use colab::Colab;
pub use harness_sandbox::BoxFuture;
pub use jobs::{Ending, JobEnd, JobState, JobStatus, Jobs, Settings, SubmitError};
#[cfg(target_os = "linux")]
pub use local::{Local, Most};
pub use spec::{Environment, JobSpec, Needs};
