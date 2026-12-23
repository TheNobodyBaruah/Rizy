use crate::{Content, ModelDescriptor, ModelId, Request};
use serde::{Deserialize, Serialize};
use std::{pin::Pin, time::Duration};
use tokio::sync::mpsc;

/// A boxed future, so [`Provider`] can be used as a trait object.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Something that happened while the model was answering.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// More answer text.
    Text {
        /// The new piece.
        delta: String,
    },
    /// More reasoning, never mixed into the answer text.
    Reasoning {
        /// The new piece.
        delta: String,
    },
    /// The model began a tool call.
    ToolCallStarted {
        /// Identifier of the call.
        id: String,
        /// Tool name.
        name: String,
    },
    /// More of a tool call's arguments. The pieces joined so far can be shown with
    /// [`crate::partial_json::parse`].
    ToolCallArguments {
        /// Identifier of the call.
        id: String,
        /// The new piece of JSON text.
        delta: String,
    },
}

/// Why the model stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// It finished its answer.
    EndTurn,
    /// It is waiting for tool results.
    ToolUse,
    /// It reached the output limit.
    MaxTokens,
    /// It, or the provider, declined to answer.
    Refusal,
    /// The stream ended early, or nobody was listening any more.
    Aborted,
}

/// Token counts as the provider reported them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Input tokens that were not read from or written to a cache.
    pub input: u64,
    /// Generated tokens.
    pub output: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read: u64,
    /// Input tokens written to the prompt cache.
    pub cache_write: u64,
}

/// The finished answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Completion {
    /// Its blocks, in order. Only an answer that stopped with
    /// [`StopReason::ToolUse`] contains tool calls.
    pub content: Vec<Content>,
    /// Why it ended.
    pub stop_reason: StopReason,
    /// Token counts, if the provider reported them.
    pub usage: Option<Usage>,
    /// What went wrong, if the answer was aborted.
    pub abort_reason: Option<String>,
}

/// Why a request produced no answer at all.
#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    /// Too many requests, or the provider is overloaded. Worth retrying later.
    #[error("the provider cannot take requests now (status {status}): {message}")]
    RateLimited {
        /// HTTP status.
        status: u16,
        /// The provider's explanation.
        message: String,
        /// How long the provider asked callers to wait.
        retry_after: Option<Duration>,
    },
    /// The provider does not offer this model. Nothing was sent.
    #[error("model {0} is not configured for this provider")]
    UnknownModel(ModelId),
    /// The credentials were missing or refused.
    #[error("the provider refused the credentials: {0}")]
    Unauthorized(String),
    /// The conversation does not fit in the model's context window.
    #[error("the conversation is too long for the model: {0}")]
    ContextOverflow(String),
    /// The provider rejected the request for another reason.
    #[error("the provider rejected the request (status {status}): {message}")]
    Rejected {
        /// HTTP status.
        status: u16,
        /// The provider's explanation.
        message: String,
    },
    /// The provider could not be reached. The request was not sent.
    #[error("the provider could not be reached: {0}")]
    Unreachable(String),
    /// The request was sent, but no reply came. The provider may have worked on it, and may
    /// charge for it.
    #[error("the provider did not reply: {0}")]
    NoReply(String),
    /// The provider's reply did not follow its own protocol.
    #[error("the provider sent a malformed reply: {0}")]
    Malformed(String),
}

/// A source of models, speaking one wire format.
pub trait Provider: Send + Sync {
    /// The models it offers and what each supports.
    fn models(&self) -> &[ModelDescriptor];

    /// Sends `request`, pushing events into `events` as they arrive, and returns the whole
    /// answer. A full channel slows the provider down; a closed one aborts the answer.
    ///
    /// A stream that breaks after it began is an [`StopReason::Aborted`] completion, not an
    /// error, so the text received so far is kept.
    fn stream<'a>(
        &'a self,
        request: &'a Request,
        events: mpsc::Sender<Event>,
    ) -> BoxFuture<'a, Result<Completion, ProviderError>>;
}
