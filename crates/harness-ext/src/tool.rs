use serde_json::Value;
use std::pin::Pin;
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
}

impl ToolOutput {
    /// A successful result.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
            finishes: false,
        }
    }

    /// A failure for the model to see and react to.
    pub fn error(text: impl Into<String>) -> Self {
        Self {
            is_error: true,
            ..Self::text(text)
        }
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
#[derive(Clone, Debug)]
pub struct ToolContext {
    call_id: String,
    cancel: CancellationToken,
    progress: mpsc::Sender<Progress>,
}

impl ToolContext {
    /// Prepares the context of one call.
    #[must_use]
    pub fn new(
        call_id: String,
        cancel: CancellationToken,
        progress: mpsc::Sender<Progress>,
    ) -> Self {
        Self {
            call_id,
            cancel,
            progress,
        }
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
