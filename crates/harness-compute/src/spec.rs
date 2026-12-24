//! What a job is (FR-7.1).

use harness_store::{ContentHash, DataClass, secrets};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, time::Duration};

/// What the state between two chunks is called, in `out/` and then in `in/`.
pub(crate) const CHECKPOINT: &str = "checkpoint";

/// The most chunks of one job. All that is known of them is written again after each.
const MOST_CHUNKS: u32 = 1000;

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
    /// How long the program may run. This counts for each chunk.
    pub time: Duration,
}

/// Something heavy to run, described so that it can run anywhere.
///
/// The program starts in a folder of its own. It finds its inputs in `in/` and must write its
/// outputs to `out/`. It should use only such relative paths: the folder is a different one each
/// time. It has no network. It can be started again from the beginning, so nothing may depend on it
/// running once.
///
/// Long work should be done in [`chunks`](Self::chunks), so that an interruption costs little.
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
    /// If set, the program is run this many times, one after the other. `RIZY_CHUNKS` holds this
    /// number and `RIZY_CHUNK` which one it is, from 1. Each has to leave its whole state in
    /// `out/checkpoint`, and the next one finds that as `in/checkpoint`. It finds nothing else of
    /// what earlier ones wrote. Outputs are kept for each chunk.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunks: Option<u32>,
    /// How sensitive it is, inputs included. Proprietary data does not leave this computer
    /// unless the user has allowed it for the backend, and neither does data of which nobody knows it
    /// (`None`).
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
            chunks: None,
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
        if let Some(chunks) = self.chunks {
            if !(1..=MOST_CHUNKS).contains(&chunks) {
                return Err(format!(
                    "it can have 1 to {MOST_CHUNKS} chunks, not {chunks}"
                ));
            }
            let mut names = self.inputs.keys().chain(&self.outputs);
            if names.any(|name| name.split('/').next() == Some(CHECKPOINT)) {
                return Err(format!(
                    "it has chunks, so no input or output of its own can be called {CHECKPOINT}"
                ));
            }
        }
        if self.expires_after < self.needs.time.saturating_mul(self.chunks.unwrap_or(1)) {
            return Err("it expires before its time limit is over, counting all chunks".into());
        }
        let mut texts = self.args.iter().chain(self.env.values());
        if texts.any(|text| secrets::find(text).is_some()) {
            return Err("its arguments or variables hold a real credential".into());
        }
        Ok(())
    }

    /// The job that does the chunk after so many others. Backends need to know nothing of chunks.
    pub(crate) fn chunk(&self, finished: u32, checkpoint: Option<ContentHash>) -> Self {
        let mut spec = self.clone();
        if let Some(chunks) = spec.chunks.take() {
            let number = finished.saturating_add(1);
            spec.env.insert("RIZY_CHUNK".into(), number.to_string());
            spec.env.insert("RIZY_CHUNKS".into(), chunks.to_string());
            spec.outputs.push(CHECKPOINT.into());
            let checkpoint = checkpoint.map(|hash| (CHECKPOINT.into(), hash));
            spec.inputs.extend(checkpoint);
        }
        spec
    }
}
