//! What a job is (FR-7.1).

use harness_store::{ContentHash, DataClass, secrets};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

/// How long a job may take in all if nobody says, waiting included.
const WEEK: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The programs that a job finds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Environment {
    /// Whatever is installed where it runs.
    Installed,
    /// Those of a container image.
    Image {
        /// Its name, with a checksum.
        reference: String,
    },
    /// Those that a lock file lists.
    LockFile {
        /// The file.
        content: ContentHash,
    },
}

/// What a job needs to run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Needs {
    /// Processors. The program finds the number in `RIZY_CPUS`; it is told, not forced.
    pub cpus: u32,
    /// Bytes of memory. It gets no more than this.
    pub memory: u64,
    /// The kind of graphics card, if it needs one.
    pub gpu: Option<String>,
    /// How long the program may run.
    pub time: Duration,
}

/// Something heavy to run, described so that it can run anywhere.
///
/// The program starts in a folder of its own. It finds its inputs in `in/` and must write its
/// outputs to `out/`. It should use only such relative paths: the folder is a different one each
/// time. It has no network. It can be started again from the beginning, so nothing may depend on it
/// running once.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSpec {
    /// Where its programs come from.
    pub environment: Environment,
    /// Files by their name in `in/`.
    pub inputs: BTreeMap<String, ContentHash>,
    /// The program.
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Its environment variables.
    pub env: BTreeMap<String, String>,
    /// What it needs.
    pub needs: Needs,
    /// Names in `out/` of the files to keep. The job fails if one is missing.
    pub outputs: Vec<String>,
    /// How sensitive it is. Proprietary data does not leave this computer.
    pub data_class: Option<DataClass>,
    /// Whether the program could be hostile, such as code from a stranger or a model.
    pub untrusted: bool,
    /// How long after it was submitted it is given up, whether it runs or still waits.
    pub expires_after: Duration,
    /// Whatever the submitter wants to know again later. It has no effect.
    pub about: Value,
}

impl JobSpec {
    /// A trusted program without inputs or outputs.
    pub fn new(program: impl Into<String>, needs: Needs) -> Self {
        Self {
            environment: Environment::Installed,
            inputs: BTreeMap::new(),
            program: program.into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            needs,
            outputs: Vec::new(),
            data_class: None,
            untrusted: false,
            expires_after: WEEK,
            about: Value::Null,
        }
    }

    /// Finds what is wrong with it wherever it runs.
    pub(crate) fn check(&self) -> Result<(), String> {
        for name in self.inputs.keys().chain(&self.outputs) {
            let is_plain = |part: &str| !matches!(part, "" | "." | "..");
            if !name.split('/').all(is_plain) || name.contains('\0') {
                return Err(format!("{name:?} is not a plain file name"));
            }
        }
        if self.program.is_empty() {
            return Err("it names no program".into());
        }
        if self.needs.cpus == 0 {
            return Err("it needs at least one processor".into());
        }
        if self.needs.memory == 0 {
            return Err("it needs some memory".into());
        }
        if self.needs.time.is_zero() {
            return Err("it needs a time limit".into());
        }
        if self.expires_after < self.needs.time {
            return Err("it expires before its time limit is over".into());
        }
        let mut texts = self.args.iter().chain(self.env.values());
        if texts.any(|text| secrets::find(text).is_some()) {
            return Err("its arguments or variables hold a real credential".into());
        }
        Ok(())
    }
}
