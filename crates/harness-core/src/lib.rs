//! The agent loop, event channel, steering and budgets (FR-1).
//!
//! [`Agent::run`] turns a prompt into model requests and tool calls until nothing is left to do,
//! and says everything it does through one bounded channel of [`AgentEvent`]s. It knows nothing
//! of screens, files or what the tools are for. See `docs/adr/0005-agent-core.md`.

mod agent;
mod archive;
mod batch;
mod event;
mod hooks;
mod inbox;
mod jobs;
mod ledger;
mod recording;
mod replay;
mod request;
mod safety;
mod session;
mod summary;

pub use agent::{Agent, Config, Limits, RunOptions, RunReport, SetupError};
pub use archive::Archive;
pub use event::{AgentEvent, EventKind, Identity, Outcome};
/// Why a session could not be stored or read.
pub use harness_store::StoreError;
pub use hooks::{Compactor, ContextView, Hooks, Moment, NoHooks, TurnDecision, TurnReport};
pub use inbox::{Delivery, Handle, QueueMode};
pub use jobs::{Presence, job_tools};
pub use ledger::{BudgetLimit, Ledger, Reservation, Spend};
pub use replay::{Divergence, ReplayError, Rerun, Verified, fork, rerun, verify};
pub use safety::{Safety, StoredAudit};
pub use session::{Files, SessionLog};
pub use summary::Summarizer;
/// Stops a run and everything it started.
pub use tokio_util::sync::CancellationToken;

/// Heavy work that runs elsewhere, for the crates above.
pub use harness_compute as compute;
/// Model selection, for the crates above.
pub use harness_route as route;
/// Sandboxes and project trust, for the crates above.
pub use harness_sandbox as sandbox;
/// Recording, for the crates above.
pub use harness_trace as trace;
