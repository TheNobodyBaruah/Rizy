use harness_types::{ContentHash, Id};
use std::{
    io,
    path::{Path, PathBuf},
};

/// Why something could not be stored or read.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// The operating system refused.
    #[error("{}: {source}", path.display())]
    Io {
        /// The file.
        path: PathBuf,
        /// What it said.
        source: io::Error,
    },
    /// The file does not begin like a session.
    #[error("{} is not a session file", path.display())]
    NotASession {
        /// The file.
        path: PathBuf,
    },
    /// A newer version of the harness wrote the file.
    #[error("{} has format {found}, which is newer than this version can read", path.display())]
    NewerVersion {
        /// The file.
        path: PathBuf,
        /// Its format.
        found: String,
    },
    /// Another agent is writing to the session.
    #[error("{} is already open elsewhere", path.display())]
    InUse {
        /// The file.
        path: PathBuf,
    },
    /// An earlier write failed, so it is unknown what the end of the file holds.
    #[error("{} could not be written earlier; open it again to go on", path.display())]
    Broken {
        /// The file.
        path: PathBuf,
    },
    /// The session has no such entry.
    #[error("the session has no entry {0}")]
    UnknownEntry(Id),
    /// There is no such job.
    #[error("there is no job {0}")]
    UnknownJob(Id),
    /// There is no such question, or it is not open any more.
    #[error("there is no open question {0}")]
    NoSuchQuestion(Id),
    /// The data has no representation in the file.
    #[error("this cannot be stored: {0}")]
    Unstorable(#[from] serde_json::Error),
    /// The content store does not have this.
    #[error("{0} is not in the content store")]
    Missing(ContentHash),
    /// A file is not what its name says. Never use it.
    #[error("{} has been changed or damaged", path.display())]
    Corrupt {
        /// The file.
        path: PathBuf,
    },
    /// It is larger than was agreed.
    #[error("this is larger than {most} bytes")]
    TooLarge {
        /// How many bytes were allowed.
        most: u64,
    },
    /// An artefact cannot follow from something without a record.
    #[error("no artefact {0} is recorded")]
    UnknownParent(ContentHash),
    /// The database failed.
    #[error("database: {0}")]
    Database(#[from] rusqlite::Error),
    /// The key that signs the audit log cannot be used. It is never replaced, because then nobody
    /// could tell whether the older entries are real.
    #[error("{} cannot sign the audit log: {reason}", path.display())]
    AuditKey {
        /// The key's file.
        path: PathBuf,
        /// Why.
        reason: String,
    },
    /// The audit log is not as it was written.
    #[error("the audit log was changed: entry {entry} does not match its signature")]
    AuditChanged {
        /// The first entry that is wrong, or that follows a missing one.
        entry: i64,
    },
    /// The file system cannot hold the database safely.
    #[error("{} is on a file system without shared memory; move it to a local disk", path.display())]
    UnsafeLocation {
        /// The database.
        path: PathBuf,
    },
    /// The lease ran out and someone else has taken over.
    #[error("the lease was lost; someone else is doing this now")]
    LeaseLost,
    /// A table could not be written or a query could not be answered.
    #[error("table: {0}")]
    Table(String),
}

pub(crate) fn io_error(path: &Path, source: io::Error) -> StoreError {
    StoreError::Io {
        path: path.into(),
        source,
    }
}
