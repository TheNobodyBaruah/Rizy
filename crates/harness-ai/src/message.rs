use crate::ModelId;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who wrote a message. Tool results are sent by the user side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// The human, or the harness on their behalf.
    User,
    /// The model.
    Assistant,
}

/// Provider-issued data that proves where reasoning came from. It means something only to the
/// model that issued it, so it is kept byte for byte and never sent to another (FR-5.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Opaque {
    /// The model that issued it.
    #[schemars(with = "String")]
    pub issuer: ModelId,
    /// The signature or encrypted blob, verbatim.
    pub data: String,
    /// Whether `data` is the reasoning itself, encrypted, rather than a signature over it.
    pub encrypted: bool,
}

/// One block of a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Content {
    /// Plain text.
    Text {
        /// The text.
        text: String,
    },
    /// An image, for models with [`crate::Capability::Vision`].
    Image {
        /// MIME type, such as `image/png`.
        media_type: String,
        /// The bytes, base64-encoded.
        data: String,
    },
    /// The model's reasoning.
    Reasoning {
        /// Readable reasoning; empty if the provider sent only an opaque blob.
        text: String,
        /// The signature. `None` means the provider sent none, which differs from an empty one.
        opaque: Option<Opaque>,
    },
    /// The model asks for a tool to be run.
    ToolCall {
        /// Identifier the result must repeat.
        id: String,
        /// Tool name.
        name: String,
        /// An object, or the raw text as a JSON string if the model sent invalid JSON, so
        /// validation can report it back to the model.
        arguments: Value,
    },
    /// The outcome of a tool call.
    ToolResult {
        /// Identifier of the call this answers.
        call_id: String,
        /// What the tool returned.
        output: String,
        /// Whether the tool failed.
        is_error: bool,
    },
}

/// One turn of the conversation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Message {
    /// Who wrote it.
    pub role: Role,
    /// Which model wrote it, for an assistant message. Without this, the message is treated as
    /// written by a different model from the one being asked.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub model: Option<ModelId>,
    /// Its blocks, in order.
    pub content: Vec<Content>,
}

impl Message {
    /// A message from the user.
    #[must_use]
    pub fn user(content: Vec<Content>) -> Self {
        Self {
            role: Role::User,
            model: None,
            content,
        }
    }
}

impl From<&str> for Message {
    fn from(text: &str) -> Self {
        Self::user(vec![Content::Text { text: text.into() }])
    }
}

/// A tool the model may call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ToolSpec {
    /// Tool name.
    pub name: String,
    /// What it does, for the model.
    pub description: String,
    /// JSON Schema of its arguments.
    pub input_schema: Value,
}

/// One request to a model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    /// The model to ask.
    pub model: ModelId,
    /// System prompt.
    pub system: Option<String>,
    /// The conversation so far.
    pub messages: Vec<Message>,
    /// Tools the model may call.
    pub tools: Vec<ToolSpec>,
    /// Upper limit on generated tokens.
    pub max_output_tokens: u32,
}
