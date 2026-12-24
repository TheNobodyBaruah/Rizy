use crate::{Command, Ended, NoAccess, NotRun, ReachFiles, RunCommand};
use harness_types::{ContentHash, DataClass};
use serde_json::Value;
use std::{fmt, fs::File, pin::Pin, sync::Arc};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// A boxed future, so [`Tool`] can be used as a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Something a model can call.
pub trait Tool: Send + Sync {
    /// The name the model uses.
    fn name(&self) -> &str;

    /// What it does, for the model.
    fn description(&self) -> &str;

    /// Its version, for the provenance of what it makes. Change it whenever results can differ.
    fn version(&self) -> &str;

    /// JSON Schema of its arguments. Arguments are checked against it before [`Self::run`].
    fn input_schema(&self) -> Value;

    /// Whether this call must run with no other beside it.
    fn is_exclusive(&self, _arguments: &Value) -> bool {
        false
    }

    /// What this call changes, such as file paths. Calls that name the same resource run one
    /// after another, in the order the model made them.
    fn resources(&self, _arguments: &Value) -> Vec<String> {
        Vec::new()
    }

    /// What this call reads, such as file paths, named as in [`Self::resources`]. It waits for
    /// earlier calls that change them. The agent keeps a list of what it has read and changed.
    fn reads(&self, _arguments: &Value) -> Vec<String> {
        Vec::new()
    }

    /// Does the work.
    ///
    /// When the context is cancelled, clean up and return promptly: a tool that does not is
    /// dropped after a grace period. Never block the thread, because a blocked tool cannot be
    /// dropped.
    ///
    /// # Errors
    /// A failure the model should see is an [`ToolOutput::error`], not an `Err`.
    /// [`ToolFault`] means the tool itself is unusable, and ends the run.
    fn run(
        &self,
        arguments: Value,
        context: ToolContext,
    ) -> BoxFuture<'_, Result<ToolOutput, ToolFault>>;
}

/// What a tool returns to the model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    /// The result.
    pub text: String,
    /// Whether the call failed.
    pub is_error: bool,
    /// Whether this result completes the whole job. The run ends without asking the model again
    /// if every call in the batch succeeded and says so.
    pub finishes: bool,
    /// What the call made, already in the content store. The agent records where each came from
    /// and tells the model its identifier. Nothing is recorded for a failed call.
    pub artefacts: Vec<Artefact>,
    /// What the user has decided, if the call learned about it. It goes into the trace even if the
    /// call fails.
    pub decisions: Vec<Decision>,
}

/// An answer by the user, for the record. Writing one down here allows nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    /// The kind of action, as a fixed word. It is recorded at all levels, so it must not say
    /// anything about the work.
    pub action: &'static str,
    /// Whether it was a yes.
    pub granted: bool,
}

/// Something a tool made that others can build on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Artefact {
    /// The content's address.
    pub content: ContentHash,
    /// Identifiers of the artefacts it was made from. Leave none out.
    pub parents: Vec<ContentHash>,
    /// Every setting that affects the result, defaults included.
    pub settings: Value,
    /// What it is for.
    pub why: String,
}

impl ToolOutput {
    /// A successful result.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            finishes: false,
            artefacts: Vec::new(),
            decisions: Vec::new(),
        }
    }

    /// A failure for the model to see and react to.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(text)
        }
    }

    /// Adds something the call made.
    #[must_use]
    pub fn with_artefact(mut self, artefact: Artefact) -> Self {
        self.artefacts.push(artefact);
        self
    }

    /// Marks the job as complete.
    #[must_use]
    pub fn finishing(self) -> Self {
        Self {
            finishes: true,
            ..self
        }
    }
}

/// The tool cannot work at all, for example because its server is gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolFault(pub String);

/// A progress report from a running call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Progress {
    /// The call it belongs to.
    pub call_id: String,
    /// What to show.
    pub text: String,
}

/// What a running call can use.
#[derive(Clone)]
pub struct ToolContext {
    call_id: String,
    cancel: CancellationToken,
    progress: mpsc::Sender<Progress>,
    runner: Arc<dyn RunCommand>,
    files: Arc<dyn ReachFiles>,
    data_class: Option<DataClass>,
}

impl fmt::Debug for ToolContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolContext")
            .field("call_id", &self.call_id)
            .finish_non_exhaustive()
    }
}

impl ToolContext {
    /// Prepares the context of one call.
    #[must_use]
    pub fn new(
        call_id: String,
        cancel: CancellationToken,
        progress: mpsc::Sender<Progress>,
        runner: Arc<dyn RunCommand>,
        files: Arc<dyn ReachFiles>,
    ) -> Self {
        Self {
            call_id,
            cancel,
            progress,
            runner,
            files,
            data_class: None,
        }
    }

    /// Says how sensitive the session is.
    #[must_use]
    pub fn with_data_class(self, data_class: Option<DataClass>) -> Self {
        Self { data_class, ..self }
    }

    /// How sensitive the session is, if that was set. A tool that passes data on has to keep to it.
    #[must_use]
    pub fn data_class(&self) -> Option<DataClass> {
        self.data_class
    }

    /// The provider's identifier for the call. It can repeat, also within one answer.
    #[must_use]
    pub fn call_id(&self) -> &str {
        &self.call_id
    }

    /// Shows progress to the user at once. Waits while the reader is behind.
    pub async fn report(&self, text: impl Into<String>) {
        let progress = Progress {
            call_id: self.call_id.clone(),
            text: text.into(),
        };
        // Nobody listening is not the tool's problem.
        let _ = self.progress.send(progress).await;
    }

    /// Runs a command in the sandbox. This is the only way for a tool to start a program. When the
    /// call is cancelled, the command is stopped with everything it started.
    ///
    /// # Errors
    /// Returns [`NotRun`] if the command did not run. The call then fails, whatever the tool
    /// makes of it.
    pub async fn run(&self, command: Command) -> Result<Ended, NotRun> {
        self.runner.run(command).await
    }

    /// Opens a file in the agent's folder for reading. The path comes from the model, so tools must
    /// not open it in any other way.
    ///
    /// # Errors
    /// Returns [`NoAccess`] if the path is off limits or the file cannot be opened.
    pub fn open_file(&self, path: &str) -> Result<File, NoAccess> {
        self.files.open(path)
    }

    /// Creates a file in the agent's folder or replaces all of its content, in one step.
    ///
    /// # Errors
    /// Returns [`NoAccess`] if the path is off limits or the file cannot be written.
    pub fn replace_file(&self, path: &str, content: &[u8]) -> Result<(), NoAccess> {
        self.files.replace(path, content)
    }

    /// Waits until the call should stop.
    pub async fn cancelled(&self) {
        self.cancel.cancelled().await;
    }

    /// The token behind [`Self::cancelled`], to pass on to anything the tool starts.
    #[must_use]
    pub fn token(&self) -> CancellationToken {
        self.cancel.clone()
    }
}
