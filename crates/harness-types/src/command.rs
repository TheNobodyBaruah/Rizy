use std::{collections::BTreeMap, path::PathBuf, time::Duration};

/// A program to run in a sandbox, and all that it may touch.
///
/// It is shared by the crate that asks for it and the one that runs it, which may not know each
/// other. The program sees nothing of the caller's environment or files except what is named here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// The program, looked up inside the sandbox.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Its environment variables, besides a few harmless ones that the sandbox sets.
    pub env: BTreeMap<String, String>,
    /// Where it starts, which must be in one of the folders below. By default that is the first
    /// folder it may change, or else the first it may read.
    pub folder: Option<PathBuf>,
    /// Files and folders it may read.
    pub reads: Vec<PathBuf>,
    /// Files and folders it may also change.
    pub writes: Vec<PathBuf>,
    /// What it reads on its standard input.
    pub stdin: Vec<u8>,
    /// How long it may take. Without one a default applies: there is always a limit.
    pub timeout: Option<Duration>,
}

impl Command {
    /// A program without arguments that may touch nothing.
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }
}

/// How a program ended that did run in its sandbox.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ended {
    /// Its exit code, or 128 plus the number of the signal that ended it.
    pub code: i32,
    /// Whether it was stopped because its time was up.
    pub timed_out: bool,
    /// What it wrote to its standard output.
    pub stdout: Vec<u8>,
    /// What it wrote to its standard error.
    pub stderr: Vec<u8>,
    /// Whether it wrote more than is kept here.
    pub truncated: bool,
}
