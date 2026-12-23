//! Activity capture, trajectory records and replay (FR-5).
//!
//! A [`Tracer`] writes what an agent does, one line per step, if the user has turned that on.
//! [`Traces`] reads the files, finds and exports steps, adds verdicts and removes what is too
//! old. Nothing here can send anything anywhere. See `docs/adr/0007-traces.md`; the format is
//! published in `docs/schemas/`.

mod config;
mod export;
mod prune;
mod read;
mod replay;
mod scrub;
mod step;
mod tracer;
mod write;

pub use config::{ConfigError, TraceConfig};
pub use harness_store::{ContentHash, DataClass, Database, Id, StepFilter, StoreError};
pub use prune::{Hold, Pruned};
pub use read::{Traces, compare_scores};
pub use replay::{Trajectory, difference};
pub use step::{
    Agent, Approval, Artefacts, Block, Considered, Exit, Graded, Happened, Judgement, Level, Line,
    Mode, Note, Outcome, Params, Replayed, Resolution, Segment, Signature, Skipped, Started, Step,
    StepContent, Timing, Tokens, ToolRun, VERSION, json_schemas,
};
pub use tracer::{Begin, ToolEnd, Tracer};
pub use write::SegmentWriter;

/// Why something could not be recorded or read.
#[derive(Debug, thiserror::Error)]
pub enum TraceError {
    /// A file or the database failed.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// A trace file could not be used.
    #[error("{file}: {source}")]
    Io {
        /// The file.
        file: String,
        /// What the operating system said.
        source: std::io::Error,
    },
    /// A step names a parent that is not in its session's trace.
    #[error("step {step} follows {parent}, which is not recorded")]
    UnknownParent {
        /// The step.
        step: Id,
        /// Its parent.
        parent: Id,
    },
    /// Another step has this identifier.
    #[error("step {0} is recorded already")]
    DuplicateStep(Id),
    /// There is no such step.
    #[error("step {0} is not recorded")]
    UnknownStep(Id),
    /// The step was recorded without content, which a replay needs.
    #[error("step {0} was recorded without content, so it cannot be replayed")]
    NoContent(Id),
    /// Reasoning that one model signed would go to another.
    #[error("step {step} has reasoning that {issuer} signed; it must not go to {model}")]
    ForeignSignature {
        /// The step after which the conversation would continue.
        step: Id,
        /// The model that signed it.
        issuer: String,
        /// The model that would receive it.
        model: String,
    },
    /// Nothing would be recorded.
    #[error("recording is off, and without a trace there is nothing to compare")]
    Off,
    /// The step holds more or less than its level says.
    #[error("step {0} does not match its trace level")]
    WrongLevel(Id),
    /// A newer version of the harness wrote the file.
    #[error("{file} has format {found}, which is newer than this version can read")]
    NewerVersion {
        /// The file.
        file: String,
        /// Its format.
        found: String,
    },
    /// The export was declared for less sensitive data than it would contain.
    #[error("step {step} is {class} data, which must not go into an export declared {declared}")]
    TooSensitive {
        /// The step.
        step: Id,
        /// Its class. Data without a class counts as proprietary.
        class: DataClass,
        /// What the export was declared as.
        declared: DataClass,
    },
    /// The user's settings do not allow exports of this class.
    #[error("exports may hold {allowed} data at most, not {declared}")]
    ExportNotAllowed {
        /// The configured limit.
        allowed: DataClass,
        /// What the export was declared as.
        declared: DataClass,
    },
    /// Someone is grading or recording this session.
    #[error("the trace of session {0} is in use")]
    InUse(Id),
    /// Steps are being recorded, so nothing can be deleted now.
    #[error("steps are being recorded; try again when no agent is working")]
    Busy,
    /// Two scores were made in different ways.
    #[error("these scores cannot be compared: {0}")]
    NotComparable(String),
}

pub(crate) fn io_error(file: impl std::fmt::Display, source: std::io::Error) -> TraceError {
    TraceError::Io {
        file: file.to_string(),
        source,
    }
}
