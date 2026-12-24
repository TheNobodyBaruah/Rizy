//! Append-only sessions, provenance and the content store (FR-4).
//!
//! This crate knows files and records, not messages or models:
//! - [`Session`]: a conversation as a file of lines that are only ever added.
//! - [`ContentStore`]: large files, addressed by hash.
//! - [`TableWriter`] and [`query`]: columnar files in the content store.
//! - [`Manifest`]: where each artefact came from.
//! - [`Database`]: jobs, questions about them, the audit log and the candidate ledger.
//!
//! See `docs/adr/0006-sessions-and-storage.md`.

mod audit;
mod candidate;
mod content;
mod database;
mod error;
mod manifest;
mod question;
mod session;
mod table;
mod trace_index;

pub use audit::AuditState;
pub use candidate::{Candidate, CandidateLease, Novelty, Reference, StructureKey, check_novelty};
pub use content::ContentStore;
pub use database::{AuditEntry, Database, Job, JobLease, JobView};
pub use error::StoreError;
/// Shared types, for the crates above.
pub use harness_types::{ContentHash, DataClass, Id, secrets};
pub use manifest::{Manifest, Origin, Record};
pub use question::StoredQuestion;
pub use session::{Entry, Session, create_folder};
pub use table::{TableWriter, query};
pub use trace_index::{StepFilter, StepRow, VerdictRow};
