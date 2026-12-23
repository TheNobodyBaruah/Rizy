//! Anthropic's Messages API.

use crate::{
    Assembler, Capability, Content, Message, ModelDescriptor, Request, Role, StopReason, Usage,
    assembler::Interrupted,
};
use serde::Deserialize;
use serde_json::{Value, json};

pub const PATH: &str = "/messages";
const VERSION: &str = "2026-10-21";

pub fn headers(key: &str) -> Vec<(String, String)> {
    vec![
        ("x-api-key".into(), key.into()),
        ("anthropic-version".into(), VERSION.into()),
    ]
}

pub fn body(model: &ModelDescriptor, request: &Request, messages: &[Message]) -> Value {
    let message = |m: &Message| {
        let role = if m.role == Role::User {
            "user"
        } else {
            "assistant"
        };
        let content: Vec<_> = m.content.iter().filter_map(block).collect();
        // The API refuses a message without content.
        (!content.is_empty()).then(|| json!({"role": role, "content": content}))
    };
    let mut body = json!({
        "model": model.id.name(),
        "max_tokens": request.max_output_tokens,
        "stream": true,
        "messages": messages.iter().filter_map(message).collect::<Vec<_>>(),
    });
    if let Some(system) = &request.system {
        body["system"] = json!([{"type": "text", "text": system}]);
    }
    if !request.tools.is_empty() {
        let tool = |t: &crate::ToolSpec| json!({"name": t.name, "description": t.description, "input_schema": t.input_schema});
        body["tools"] = request.tools.iter().map(tool).collect();
    }
    if model.capabilities.contains(&Capability::Reasoning) {
        // Most models leave the reasoning text empty unless asked for it.
        body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
    }
    if model.capabilities.contains(&Capability::PromptCaching) {
        // One breakpoint after the fixed part and one after the conversation so far. Gateways
        // that reject breakpoints are configured without the capability.
        for pointer in ["/system", "/messages"] {
            let last = body.pointer_mut(pointer).and_then(Value::as_array_mut);
            let Some(mut last) = last.and_then(|list| list.last_mut()) else {
                continue;
            };
            if pointer == "/messages" {
                let blocks = last["content"].as_array_mut();
                let Some(block) = blocks.and_then(|blocks| blocks.last_mut()) else {
                    continue;
                };
                last = block;
            }
            if !last["type"]
                .as_str()
                .unwrap_or_default()
                .contains("thinking")
            {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
        }
    }
    body
}

fn block(content: &Content) -> Option<Value> {
    Some(match content {
        Content::Text { text } if text.is_empty() => return None, // the API refuses these
        Content::Text { text } => json!({"type": "text", "text": text}),
        Content::Image { media_type, data } => json!({
            "type": "image", "source": {"type": "base64", "media_type": media_type, "data": data},
        }),
        Content::Reasoning { text, opaque } => match opaque {
            None => return None, // unsigned reasoning is refused
            Some(o) if o.encrypted => json!({"type": "redacted_thinking", "data": o.data}),
            Some(o) => json!({"type": "thinking", "thinking": text, "signature": o.data}),
        },
        Content::ToolCall {
            id,
            name,
            arguments,
        } => {
            // The API accepts only objects, so invalid JSON goes back wrapped.
            let input = if arguments.is_object() {
                arguments.clone()
            } else {
                json!({"invalid_json": arguments})
            };
            json!({"type": "tool_use", "id": id, "name": name, "input": input})
        }
        Content::ToolResult {
            call_id,
            output,
            is_error,
        } => json!({
            "type": "tool_result", "tool_use_id": call_id, "content": output, "is_error": is_error,
        }),
    })
}

/// The events and fields that matter here. Anything else is ignored, as the API asks.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Wire {
    MessageStart {
        message: Start,
    },
    ContentBlockStart {
        index: u64,
        content_block: Opening,
    },
    ContentBlockDelta {
        index: u64,
        delta: Piece,
    },
    MessageDelta {
        delta: Ending,
        usage: Option<Counts>,
    },
    Error {
        error: Value,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Start {
    usage: Option<Counts>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Opening {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    RedactedThinking {
        data: String,
    },
    ToolUse {
        id: String,
        name: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Piece {
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        thinking: String,
    },
    SignatureDelta {
        signature: String,
    },
    InputJsonDelta {
        partial_json: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Ending {
    stop_reason: Option<String>,
}

/// Running totals: a later count replaces an earlier one.
#[derive(Deserialize)]
struct Counts {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

#[derive(Default)]
pub struct Decoder {
    finish: Option<String>,
    pub usage: Option<Usage>,
}

impl Decoder {
    pub async fn event(&mut self, data: &str, out: &mut Assembler) -> Result<(), Interrupted> {
        let event =
            serde_json::from_str(data).map_err(|e| Interrupted::Malformed(e.to_string()))?;
        match event {
            Wire::MessageStart { message } => self.count(message.usage),
            Wire::MessageDelta { delta, usage } => {
                self.finish = delta.stop_reason.or(self.finish.take());
                self.count(usage);
            }
            Wire::ContentBlockStart {
                index,
                content_block,
            } => match content_block {
                Opening::Text { text } => out.text(&text).await?,
                Opening::Thinking { thinking } => out.reasoning(&thinking).await?,
                Opening::RedactedThinking { data } => out.encrypted_reasoning(&data),
                Opening::ToolUse { id, name } => out.tool_call(index, &id, &name).await?,
                Opening::Other => {}
            },
            Wire::ContentBlockDelta { index, delta } => match delta {
                Piece::TextDelta { text } => out.text(&text).await?,
                Piece::ThinkingDelta { thinking } => out.reasoning(&thinking).await?,
                Piece::SignatureDelta { signature } => out.opaque(&signature),
                Piece::InputJsonDelta { partial_json } => {
                    out.arguments(index, &partial_json).await?
                }
                Piece::Other => {}
            },
            Wire::Error { error } => {
                return Err(Interrupted::Provider(crate::endpoint::explain(&error)));
            }
            Wire::Other => {}
        }
        Ok(())
    }

    fn count(&mut self, counts: Option<Counts>) {
        let Some(counts) = counts else { return };
        let usage = self.usage.get_or_insert_default();
        for (total, new) in [
            (&mut usage.input, counts.input_tokens),
            (&mut usage.output, counts.output_tokens),
            (&mut usage.cache_read, counts.cache_read_input_tokens),
            (&mut usage.cache_write, counts.cache_creation_input_tokens),
        ] {
            *total = new.unwrap_or(*total);
        }
    }

    /// Why the answer ended, or `None` if the provider never said.
    pub fn stop_reason(&self) -> Option<StopReason> {
        Some(match self.finish.as_deref()? {
            "tool_use" => StopReason::ToolUse,
            "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
            "refusal" => StopReason::Refusal,
            _ => StopReason::EndTurn,
        })
    }
}
