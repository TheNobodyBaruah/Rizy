use harness_types::{Command, Ended};
use serde_json::Value;
use std::{fmt, fs::File, pin::Pin, sync::Arc};

/// A boxed future, so [`Sandbox`] can be used as a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How strongly a program is kept apart from the machine, the weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Tier {
    /// The operating system's own means, for trusted local work.
    Process,
    /// A sandbox that hands over a graphics card and nothing else.
    Gpu,
    /// A small virtual machine, for untrusted work.
    MicroVm,
}

impl Tier {
    /// The only tier in which this command may run. A virtual machine cannot use a graphics card,
    /// so that need decides first.
    #[must_use]
    pub fn of(command: &Command) -> Self {
        match (command.gpu, command.untrusted) {
            (true, _) => Self::Gpu,
            (false, true) => Self::MicroVm,
            (false, false) => Self::Process,
        }
    }

    /// Refuses a command that belongs into another tier.
    pub(crate) fn admit(self, command: &Command) -> Result<(), SandboxError> {
        let needed = Self::of(command);
        if needed == self {
            return Ok(());
        }
        let reason = format!("it needs the {needed} sandbox, not the {self} sandbox");
        Err(SandboxError::Refused { reason })
    }

    /// Its name in the audit log and in traces.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Process => "process",
            Self::MicroVm => "microvm",
            Self::Gpu => "gpu",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Either the program did not run, or nobody can say how it ended.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    /// The sandbox could not be started, so neither was the program.
    #[error("the {tier} sandbox cannot start: {reason}")]
    Unavailable {
        /// Which kind.
        tier: Tier,
        /// Why.
        reason: String,
    },
    /// The sandbox was stopped from outside, for example because memory ran out. The program may
    /// have done some of its work.
    #[error("the {tier} sandbox was stopped, and what the program did is unknown: {reason}")]
    Lost {
        /// Which kind.
        tier: Tier,
        /// What is known.
        reason: String,
    },
    /// The request itself is not allowed, so nothing was started.
    #[error("the command is not allowed: {reason}")]
    Refused {
        /// Why.
        reason: String,
    },
}

/// A request that a sandboxed program made, for the audit log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outbound {
    /// Such as `GET`.
    pub method: String,
    /// Where to. The program chose this text if the request was refused.
    pub host: String,
    /// Names of the keys that are sent along.
    pub secrets: Vec<String>,
    /// Why it was not sent, if so.
    pub refused: Option<String>,
}

/// Writes a request to the audit log. It is called before the request is sent, and if it fails,
/// nothing is sent.
pub type Recorder = Arc<dyn Fn(&Outbound) -> Result<(), String> + Send + Sync>;

/// Is given what a program writes to its output and its errors, while it runs and without a limit on
/// the amount. Real credentials are taken out first. It must not block.
pub type Watcher = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// One way to keep a program apart from the machine.
///
/// An implementation must never run the program in any other way than the one its tier names.
pub trait Sandbox: Send + Sync {
    /// What it provides.
    fn tier(&self) -> Tier;

    /// Starts and ends an empty sandbox, to find out whether that works right now.
    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>>;

    /// The hosts that this program can reach, for the audit log.
    fn hosts(&self, _: &Command) -> Vec<String> {
        Vec::new()
    }

    /// Names of the credentials that the user lets programs see, for the audit log.
    fn credentials(&self) -> Vec<String> {
        Vec::new()
    }

    /// Runs a program and waits for it. A program that fails is not an error. Dropping the future
    /// stops the program and everything it started.
    fn run(
        &self,
        command: Command,
        record: Recorder,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        self.run_watched(command, record, Arc::new(|_| {}))
    }

    /// The same, but the program's output can be followed while it runs.
    fn run_watched(
        &self,
        command: Command,
        record: Recorder,
        watcher: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>>;
}

/// Where security decisions are written down. What cannot be written down must not happen.
pub trait AuditLog: Send + Sync {
    /// Adds a line.
    ///
    /// # Errors
    /// Returns the reason if it could not be written.
    fn write(&self, actor: &str, action: &str, detail: &Value) -> Result<(), String>;
}

/// Why a file could not be used.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FenceError {
    /// The path is off limits.
    #[error("{path:?} may not be used: {reason}")]
    Refused {
        /// As it was given.
        path: String,
        /// Why.
        reason: String,
    },
    /// The path is fine, but the operation did not work.
    #[error("{path:?}: {reason}")]
    Failed {
        /// As it was given.
        path: String,
        /// Why.
        reason: String,
    },
}

/// The one folder whose files a tool can reach.
pub trait Folder: Send + Sync {
    /// Opens a file for reading.
    ///
    /// # Errors
    /// Returns [`FenceError`] if it is off limits or cannot be opened.
    fn open(&self, path: &str) -> Result<File, FenceError>;

    /// Creates a file or replaces all of its content, in one step: nobody ever sees half of it.
    ///
    /// # Errors
    /// Returns [`FenceError`] if it is off limits or cannot be written.
    fn replace(&self, path: &str, content: &[u8]) -> Result<(), FenceError>;
}
