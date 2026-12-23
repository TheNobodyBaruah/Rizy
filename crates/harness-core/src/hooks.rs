use crate::Outcome;
use harness_ai::{BoxFuture, Message};
use serde::Serialize;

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Moment {
    /// Before a new prompt joins an existing conversation.
    BeforePrompt,
    /// After a turn that worked.
    AfterTurn,
    /// The model said the conversation is too long. The request is then sent once more.
    Overflow,
}

/// Shortens the conversation that is sent to models.
pub trait Compactor: Send + Sync {
    /// Returns a replacement for `messages`, or `None` to leave them. Every tool call in it must
    /// be followed by its results. The agent's stored history is not affected.
    fn compact<'a>(
        &'a self,
        moment: Moment,
        messages: &'a [Message],
    ) -> BoxFuture<'a, Option<Vec<Message>>>;
}
