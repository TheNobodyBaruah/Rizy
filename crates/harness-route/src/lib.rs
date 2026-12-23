//! Model policy resolution and routing decisions (FR-3).
//!
//! A caller names a stage and the capabilities it needs; [`Router::resolve`] answers with a model
//! and the reason, or a refusal. It makes no network calls, and `rizy route explain` prints the
//! same [`Decision`] that a turn acts on.

mod pin;
mod policy;
mod router;

pub use harness_ai::DataClass;
pub use pin::{InvalidPin, Need, Pin};
pub use policy::{Budget, ModelBudget, Policy, PolicyError};
pub use router::{Ask, Choice, Decision, Origin, Problem, Refusal, Router, Scope, Shortfall};

/// The model descriptors and endpoints that routing chooses from.
pub use harness_ai::{Catalogue, CatalogueError, ModelId};
