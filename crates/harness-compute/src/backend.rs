//! A place where jobs run (FR-7.4).

use crate::{BoxFuture, JobSpec, Price};
use harness_store::{ContentHash, Id};
use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc, time::Duration};

/// One start of one job. It is written down before the start, so after a crash the backend can be
/// asked what became of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LaunchId {
    /// The job.
    pub job: Id,
    /// Its first start is 1.
    pub number: u32,
}

/// What to start.
#[derive(Clone, Debug)]
pub struct Launch {
    /// Under which name.
    pub id: LaunchId,
    /// What.
    pub spec: Arc<JobSpec>,
}

/// Why a backend did not do what it was asked.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BackendError {
    /// It never will, so the job fails.
    #[error("{0}")]
    Refused(String),
    /// Not at the moment, such as without a connection. It is asked again.
    #[error("not at the moment: {0}")]
    Later(String),
    /// Only from [`Backend::launch`]: there is no free computer at the moment. Nothing was started
    /// and nothing costs, for certain. It is tried again.
    #[error("not at the moment: {0}")]
    Busy(String),
}

/// How a launch is doing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing of it exists any more, or ever did. Only then may the job be started again. This
    /// is also the answer if the place itself was taken away; that is no failure of the job.
    Missing,
    /// It is being prepared or it runs.
    Running,
    /// It is over, and its results are in the content store.
    Ended(Finished),
}

/// How a launch ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finished {
    /// The program ended with code 0 and left all of its outputs.
    Succeeded {
        /// Each with its name in the job.
        outputs: BTreeMap<String, ContentHash>,
    },
    /// It did not, or it never started.
    Failed {
        /// Why.
        reason: String,
    },
    /// It was stopped because its time was up.
    TimedOut,
}

/// What a look at a launch shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Look {
    /// More of what the program wrote, but not necessarily all there is.
    pub log: Vec<u8>,
    /// How it is doing.
    pub state: State,
}

/// A place where jobs run.
///
/// It must pass the tests in `tests/parity.rs`. A long job reaches it in chunks, as one launch after
/// the other, so it does not have to know about them. It must not start a launch beside a newer one
/// of the same job. It must check each input against its hash before the program starts, and must not run a job in
/// any other way than the job asks for. Futures can be dropped at any time.
pub trait Backend: Send + Sync {
    /// Its name in the settings.
    fn name(&self) -> &str;

    /// Whether a job's data leaves this computer.
    fn is_remote(&self) -> bool;

    /// Whether it may get data that is proprietary or that nobody has classified. Elsewhere, only the
    /// user can allow that.
    fn takes_private(&self) -> bool {
        !self.is_remote()
    }

    /// How often to look at a launch.
    fn poll_every(&self) -> Duration;

    /// Whether it can run this at all.
    ///
    /// # Errors
    /// Returns the reason if not.
    fn accept(&self, spec: &JobSpec) -> Result<(), String>;

    /// The most that one launch of this costs. If that is not certain, it must be
    /// [`Price::Unknown`], never a guess. It is asked right before each launch.
    fn price<'a>(&'a self, spec: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>>;

    /// Where and how protected it would run, for the audit log. It must contain `sandbox_tier`.
    fn place(&self, spec: &JobSpec) -> Value;

    /// Starts a job and returns, without waiting for its end.
    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>>;

    /// Finds out how a launch is doing, and what it wrote after the first `from` bytes.
    fn look(&self, id: LaunchId, from: u64) -> BoxFuture<'_, Result<Look, BackendError>>;

    /// Stops a launch if it runs, and deletes all that is left of it. It may be gone already.
    /// [`BackendError::Later`] means that it may still run. After [`BackendError::Refused`] nothing
    /// runs, but something is left that cannot be deleted.
    fn clear(&self, id: LaunchId) -> BoxFuture<'_, Result<(), BackendError>>;

    /// This process does not watch the launch any more. What cannot go on without it has to stop.
    fn let_go(&self, id: LaunchId);
}
