use crate::{Completion, Content, Event, ModelId, Opaque, StopReason, Usage};
use serde_json::{Map, Value};
use tokio::sync::mpsc;

/// Why an answer cannot continue.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Interrupted {
    /// The receiver of events was dropped, so the answer is no longer wanted.
    #[error("nobody is receiving the events")]
    ConsumerGone,
    /// The provider sent arguments for a tool call it never started.
    #[error("arguments arrived for tool call {0}, which never started")]
    UnknownCall(u64),
    /// The provider reported an error in the middle of its answer.
    #[error("the provider reported an error: {0}")]
    Provider(String),
    /// Part of the stream could not be understood.
    #[error("the provider sent a malformed reply: {0}")]
    Malformed(String),
}

/// Turns the pieces of an answer into events and a [`Completion`]. Adapters translate their wire
/// format into these calls, so they all assemble answers the same way.
#[derive(Debug)]
pub struct Assembler {
    model: ModelId,
    events: mpsc::Sender<Event>,
    blocks: Vec<Block>,
}

#[derive(Debug)]
enum Block {
    Done(Content),
    Call {
        key: u64,
        id: String,
        name: String,
        json: String,
    },
}

impl Assembler {
    /// Starts an answer from `model`, reporting to `events`.
    #[must_use]
    pub fn new(model: ModelId, events: mpsc::Sender<Event>) -> Self {
        Self {
            model,
            events,
            blocks: Vec::new(),
        }
    }

    async fn send(&self, event: Event) -> Result<(), Interrupted> {
        self.events
            .send(event)
            .await
            .map_err(|_| Interrupted::ConsumerGone)
    }

    /// Waits until nobody is receiving events.
    pub(crate) async fn closed(&self) {
        self.events.closed().await;
    }

    pub(crate) fn has_tool_calls(&self) -> bool {
        self.blocks
            .iter()
            .any(|block| matches!(block, Block::Call { .. }))
    }

    /// Adds answer text. An empty piece is ignored.
    ///
    /// # Errors
    /// [`Interrupted::ConsumerGone`] if nobody is listening.
    pub async fn text(&mut self, delta: &str) -> Result<(), Interrupted> {
        if delta.is_empty() {
            return Ok(());
        }
        if let Some(Block::Done(Content::Text { text })) = self.blocks.last_mut() {
            text.push_str(delta);
        } else {
            self.blocks
                .push(Block::Done(Content::Text { text: delta.into() }));
        }
        self.send(Event::Text {
            delta: delta.into(),
        })
        .await
    }

    /// Adds reasoning text. Reasoning after a signature starts a new block, even an empty one,
    /// since a provider may sign reasoning that it does not show.
    ///
    /// # Errors
    /// [`Interrupted::ConsumerGone`] if nobody is listening.
    pub async fn reasoning(&mut self, delta: &str) -> Result<(), Interrupted> {
        if let Some(Block::Done(Content::Reasoning { text, opaque: None })) = self.blocks.last_mut()
        {
            text.push_str(delta);
        } else {
            let block = Content::Reasoning {
                text: delta.into(),
                opaque: None,
            };
            self.blocks.push(Block::Done(block));
        }
        if delta.is_empty() {
            return Ok(());
        }
        self.send(Event::Reasoning {
            delta: delta.into(),
        })
        .await
    }

    /// Records reasoning that the provider sent only in encrypted form.
    pub fn encrypted_reasoning(&mut self, data: &str) {
        let opaque = Opaque {
            issuer: self.model.clone(),
            data: data.into(),
            encrypted: true,
        };
        let block = Content::Reasoning {
            text: String::new(),
            opaque: Some(opaque),
        };
        self.blocks.push(Block::Done(block));
    }

    /// Attaches a signature, verbatim, to the reasoning just received, or
    /// records it alone if there was none.
    pub fn opaque(&mut self, data: &str) {
        let new = Some(Opaque {
            issuer: self.model.clone(),
            data: data.into(),
            encrypted: false,
        });
        if let Some(Block::Done(Content::Reasoning {
            opaque: opaque @ None,
            ..
        })) = self.blocks.last_mut()
        {
            *opaque = new;
        } else {
            let block = Content::Reasoning {
                text: String::new(),
                opaque: new,
            };
            self.blocks.push(Block::Done(block));
        }
    }

    /// Starts a tool call. `key` is however the wire format tells concurrent calls apart.
    ///
    /// # Errors
    /// [`Interrupted::ConsumerGone`] if nobody is listening.
    pub async fn tool_call(&mut self, key: u64, id: &str, name: &str) -> Result<(), Interrupted> {
        let json = String::new();
        self.blocks.push(Block::Call {
            key,
            id: id.into(),
            name: name.into(),
            json,
        });
        self.send(Event::ToolCallStarted {
            id: id.into(),
            name: name.into(),
        })
        .await
    }

    /// Adds a piece of a tool call's arguments.
    ///
    /// # Errors
    /// [`Interrupted::UnknownCall`] if `key` was never started, or
    /// [`Interrupted::ConsumerGone`] if nobody is listening.
    pub async fn arguments(&mut self, key: u64, delta: &str) -> Result<(), Interrupted> {
        let call = self.blocks.iter_mut().rev().find_map(|block| match block {
            Block::Call {
                key: k, id, json, ..
            } if *k == key => Some((id, json)),
            _ => None,
        });
        let (id, json) = call.ok_or(Interrupted::UnknownCall(key))?;
        json.push_str(delta);
        if delta.is_empty() {
            return Ok(());
        }
        let id = id.clone();
        self.send(Event::ToolCallArguments {
            id,
            delta: delta.into(),
        })
        .await
    }

    /// Ends an answer that broke off, keeping its text and the reason.
    #[must_use]
    pub fn abort(self, reason: impl ToString, usage: Option<Usage>) -> Completion {
        let abort_reason = Some(reason.to_string());
        Completion {
            abort_reason,
            ..self.finish(StopReason::Aborted, usage)
        }
    }

    /// Ends the answer. Unless the model stopped to use tools, all its tool calls are dropped,
    /// finished or not, so that
    /// nothing runs on the strength of half an answer.
    #[must_use]
    pub fn finish(self, stop_reason: StopReason, usage: Option<Usage>) -> Completion {
        let runs_tools = stop_reason == StopReason::ToolUse;
        let content = self.blocks.into_iter().filter_map(|block| match block {
            Block::Done(content) => Some(content),
            Block::Call { .. } if !runs_tools => None,
            Block::Call { id, name, json, .. } => {
                let arguments = if json.trim().is_empty() {
                    Value::Object(Map::new())
                } else {
                    serde_json::from_str(&json).unwrap_or(Value::String(json))
                };
                Some(Content::ToolCall {
                    id,
                    name,
                    arguments,
                })
            }
        });
        Completion {
            content: content.collect(),
            stop_reason,
            usage,
            abort_reason: None,
        }
    }
}
