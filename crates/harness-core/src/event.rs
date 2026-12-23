use crate::{BudgetLimit, CancellationToken, Moment, Spend};
use harness_ai::{Message, ModelId};
use harness_route::{Decision, Refusal};
use harness_types::Id;
use serde::Serialize;
use std::time::Duration;
use tokio::{sync::mpsc, time::timeout};

/// Which agent something came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Identity {
    /// The agent.
    pub agent: Id,
    /// How many agents are above it.
    pub depth: u32,
}

impl Identity {
    /// A new agent with none above it.
    #[must_use]
    pub fn root() -> Self {
        Self::child(0)
    }

    /// A new agent with `depth` agents above it.
    #[must_use]
    pub fn child(depth: u32) -> Self {
        Self {
            agent: Id::generate(),
            depth,
        }
    }
}

/// One thing that happened, and which agent did it.
#[derive(Clone, Debug, Serialize)]
pub struct AgentEvent {
    /// The agent.
    pub agent: Id,
    /// How many agents are above it.
    pub depth: u32,
    /// What happened.
    #[serde(flatten)]
    pub kind: EventKind,
}

/// What happened.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "event", content = "data", rename_all = "snake_case")]
pub enum EventKind {
    /// A message joined the conversation. An answer with tool calls is announced before they run.
    Message(Message),
    /// A turn began. Turns count from 1 in each run.
    TurnStarted {
        /// The turn.
        turn: u32,
        /// Identifies it everywhere: in the session, in provenance and in the trace.
        step: Id,
    },
    /// A model was chosen, or refused, for this turn.
    ModelResolved(Box<Decision>),
    /// A request went to the model.
    Requested {
        /// The model.
        model: ModelId,
    },
    /// The model is answering.
    Model(harness_ai::Event),
    /// The provider is busy or unreachable. The same request goes out again after a wait.
    Retrying {
        /// How long the wait is.
        wait: Duration,
        /// What the provider said.
        reason: String,
    },
    /// A tool began to run.
    ToolStarted {
        /// The call.
        call_id: String,
        /// The tool.
        name: String,
    },
    /// A running tool has something to show.
    ToolProgress {
        /// The call.
        call_id: String,
        /// What to show.
        text: String,
    },
    /// A call has its result, whether or not the tool ran.
    ToolFinished {
        /// The call.
        call_id: String,
        /// The result.
        output: String,
        /// Whether it failed.
        is_error: bool,
    },
    /// The conversation sent to models was shortened. The history was not.
    Compacted {
        /// When.
        moment: Moment,
        /// Messages before.
        before: usize,
        /// Messages after.
        after: usize,
    },
    /// The conversation could not be shortened and stays as it is.
    CompactionFailed {
        /// When.
        moment: Moment,
        /// What went wrong.
        reason: String,
    },
    /// The agent is idle. This is the last event of every run, and the only one that means so.
    Settled {
        /// How the run ended.
        outcome: Outcome,
        /// What has been spent from this agent's budget, by it and by any agent that shares it.
        spend: Spend,
    },
}

/// How a run ended. Only [`Outcome::Done`] leaves no queued message behind.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum Outcome {
    /// There was nothing left to do.
    Done,
    /// The caller cancelled it.
    Cancelled,
    /// The host's turn-end hook stopped it.
    Stopped,
    /// It reached the limit on turns.
    TurnLimit,
    /// The model's answer hit the output limit.
    OutputLimit,
    /// The model or its provider declined to answer.
    Declined,
    /// The conversation does not fit the model, even after compaction.
    ContextOverflow,
    /// The next request could have exceeded a budget.
    BudgetSpent {
        /// Which one.
        limit: BudgetLimit,
    },
    /// No model may be used.
    Refused(Refusal),
    /// A provider or a tool broke.
    Failed {
        /// What happened.
        reason: String,
    },
}

/// Sends one run's events.
pub struct Emitter {
    sender: mpsc::Sender<AgentEvent>,
    identity: Identity,
    cancel: CancellationToken,
    grace: Duration,
    /// Nobody read the channel for a whole grace period after the cancellation.
    abandoned: bool,
}

impl Emitter {
    pub fn new(
        sender: mpsc::Sender<AgentEvent>,
        identity: Identity,
        cancel: CancellationToken,
        grace: Duration,
    ) -> Self {
        Self {
            sender,
            identity,
            cancel,
            grace,
            abandoned: false,
        }
    }

    /// Waits for room in the channel, so a slow reader slows the run. After a cancellation it
    /// waits only for the grace period, and once that has passed it drops what does not fit.
    pub async fn emit(&mut self, kind: EventKind) {
        let Identity { agent, depth } = self.identity;
        let last = matches!(kind, EventKind::Settled { .. });
        let event = AgentEvent { agent, depth, kind };
        if self.abandoned && !last {
            let _ = self.sender.try_send(event);
            return;
        }
        let permit = tokio::select! {
            biased;
            permit = self.sender.reserve() => permit,
            () = self.cancel.cancelled() => match timeout(self.grace, self.sender.reserve()).await {
                Ok(permit) => permit,
                Err(_) => {
                    self.abandoned = true;
                    return;
                }
            },
        };
        // A closed channel means nobody wants to know, which is no reason to stop working.
        if let Ok(permit) = permit {
            permit.send(event);
        }
    }
}
