//! Append-only sessions, provenance and the content store (FR-4).
//!
//! This crate knows files and records, not messages or models:
//! - [`Session`]: a conversation as a file of lines that are only ever added.
//! - [`ContentStore`]: large files, addressed by hash.
//! - [`TableWriter`] and [`query`]: columnar files in the content store.
//! - [`Manifest`]: where each artefact came from.
//! - [`Database`]: jobs, the audit log and the candidate ledger.
//!
//! See `docs/adr/0006-sessions-and-storage.md`.

mod candidate;
mod content;
mod database;
mod error;
mod manifest;
mod session;
mod table;

pub use candidate::{Candidate, CandidateLease, Novelty, Reference, StructureKey, check_novelty};
pub use content::ContentStore;
pub use database::{AuditEntry, Database, Job, JobLease};
pub use error::StoreError;
pub use harness_types::ContentHash;
pub use manifest::{Manifest, Origin, Record};
pub use session::{Entry, Session};
pub use table::{TableWriter, query};
