//! The agent loop, event channel, steering and budgets (FR-1).
//!
//! [`Agent::run`] turns a prompt into model requests and tool calls until nothing is left to do,
//! and says everything it does through one bounded channel of [`AgentEvent`]s. It knows nothing
//! of screens, files or what the tools are for. See `docs/adr/0005-agent-core.md`.

mod agent;
mod batch;
mod event;
mod hooks;
mod inbox;
mod ledger;

pub use agent::{Agent, Config, Limits, RunOptions, RunReport, SetupError};
pub use event::{AgentEvent, EventKind, Identity, Outcome};
pub use hooks::{Compactor, Hooks, Moment, NoHooks, TurnDecision, TurnReport};
pub use inbox::{Delivery, Handle, QueueMode};
pub use ledger::{BudgetLimit, Ledger, Reservation, Spend};
/// Stops a run and everything it started.
pub use tokio_util::sync::CancellationToken;

/// Model selection, for the crates above.
pub use harness_route as route;
