use crate::{Files, Outcome};
use harness_ai::{BoxFuture, Message};
use harness_route::{DataClass, Pin};
use harness_trace::Tracer;
use serde::{Deserialize, Serialize};

/// Lets the host follow and steer a run.
pub trait Hooks: Send + Sync {
    /// Called after every turn, except when the run was cancelled. After an error the answer is
    /// ignored.
    fn on_turn_end<'a>(&'a self, _report: &'a TurnReport<'a>) -> BoxFuture<'a, TurnDecision> {
        Box::pin(async { TurnDecision::Neutral })
    }
}

/// Never interferes.
#[derive(Clone, Copy, Debug)]
pub struct NoHooks;

impl Hooks for NoHooks {}

/// The turn that just ended.
#[derive(Clone, Copy, Debug)]
pub struct TurnReport<'a> {
    /// Which turn of the run, from 1.
    pub turn: u32,
    /// The whole conversation.
    pub messages: &'a [Message],
    /// Why the run is about to end, if the turn failed.
    pub error: Option<&'a Outcome>,
}

/// What the host wants after a turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TurnDecision {
    /// Carry on as if there were no hook.
    Neutral,
    /// End the run. Queued messages wait for the next one.
    Stop,
    /// Take another turn with this message. It counts towards the limit on turns.
    Continue(String),
}

/// When compaction is considered (FR-4.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Moment {
    /// Before a new prompt joins an existing conversation.
    BeforePrompt,
    /// After a turn that worked.
    AfterTurn,
    /// The model said the conversation is too long. The request is then sent once more.
    Overflow,
}

/// What a compactor can go by.
#[derive(Clone, Copy, Debug)]
pub struct ContextView<'a> {
    /// What is sent to models.
    pub messages: &'a [Message],
    /// Its size with the instructions and tools: as the provider counted it, plus an estimate for
    /// what came later.
    pub tokens: u64,
    /// The context window of the model that answered last.
    pub window: Option<u32>,
    /// Every file the agent has used, whatever was shortened since.
    pub files: &'a Files,
    /// How sensitive the conversation is.
    pub data_class: Option<DataClass>,
    /// The model the user chose for the session.
    pub session_pin: Option<&'a Pin>,
    /// Records requests that the compactor makes, if recording is on.
    pub tracer: &'a Tracer,
}

/// Shortens the conversation that is sent to models.
pub trait Compactor: Send + Sync {
    /// Returns a replacement for the messages, or `None` to leave them. Every tool call in it
    /// must be followed by its results. Reasoning is removed from it, since signatures cover
    /// what came before them. The agent's stored history is not affected.
    ///
    /// # Errors
    /// Returns what went wrong. The conversation then stays as it is.
    fn compact<'a>(
        &'a self,
        moment: Moment,
        view: &'a ContextView<'a>,
    ) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>>;
}
