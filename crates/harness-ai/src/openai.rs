//! OpenAI-compatible chat completions.

use crate::{
    Assembler, Content, Message, ModelDescriptor, Request, Role, StopReason, Usage,
    assembler::Interrupted,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;

pub const PATH: &str = "/chat/completions";

pub fn headers(key: &str) -> Vec<(String, String)> {
    vec![("authorization".into(), format!("Bearer {key}"))]
}

pub fn body(model: &ModelDescriptor, request: &Request, messages: &[Message]) -> Value {
    let mut out = Vec::new();
    if let Some(system) = &request.system {
        out.push(json!({"role": "system", "content": system}));
    }
    for message in messages {
        match message.role {
            Role::User => user(&message.content, &mut out),
            Role::Assistant => out.push(assistant(&message.content)),
        }
    }
    let mut body = json!({
        "model": model.id.name(),
        "max_tokens": request.max_output_tokens,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": out,
    });
    if !request.tools.is_empty() {
        let tool = |t: &crate::ToolSpec| {
            json!({"type": "function", "function": {
                "name": t.name, "description": t.description, "parameters": t.input_schema,
            }})
        };
        body["tools"] = request.tools.iter().map(tool).collect();
    }
    body
}

/// Tool results become messages of their own, which must directly follow the call. The format
/// has no failure flag, so a failed tool's output has to say that it failed.
fn user(content: &[Content], out: &mut Vec<Value>) {
    let mut parts = Vec::new();
    for block in content {
        match block {
            Content::ToolResult { call_id, output, .. } => {
                out.push(json!({"role": "tool", "tool_call_id": call_id, "content": output}));
            }
            Content::Text { text } => parts.push(json!({"type": "text", "text": text})),
            Content::Image { media_type, data } => parts.push(json!({
                "type": "image_url", "image_url": {"url": format!("data:{media_type};base64,{data}")},
            })),
            Content::Reasoning { .. } | Content::ToolCall { .. } => {}
        }
    }
    match (&parts[..], content) {
        ([], _) => {}
        // Some servers accept only a plain string from text-only models.
        ([part], _) if part["type"] == "text" => {
            out.push(json!({"role": "user", "content": part["text"]}));
        }
        _ => out.push(json!({"role": "user", "content": parts})),
    }
}

fn assistant(content: &[Content]) -> Value {
    let (mut text, mut reasoning, mut calls) = (String::new(), String::new(), Vec::new());
    for block in content {
        match block {
            Content::Text { text: more } => text.push_str(more),
            Content::Reasoning { text: more, .. } => reasoning.push_str(more),
            Content::ToolCall {
                id,
                name,
                arguments,
            } => {
                // A string holds invalid JSON exactly as the model wrote it.
                let raw = arguments
                    .as_str()
                    .map_or_else(|| arguments.to_string(), Into::into);
                calls.push(json!({
                    "id": id, "type": "function", "function": {"name": name, "arguments": raw},
                }));
            }
            Content::Image { .. } | Content::ToolResult { .. } => {}
        }
    }
    let mut message = json!({"role": "assistant", "content": text});
    if !reasoning.is_empty() {
        message["reasoning_content"] = reasoning.into();
    }
    if !calls.is_empty() {
        message["tool_calls"] = calls.into();
    }
    message
}

#[derive(Deserialize)]
struct Chunk {
    choices: Option<Vec<Choice>>,
    usage: Option<Counts>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    delta: Option<Delta>,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    /// The same under another name. Some servers send both.
    reasoning: Option<String>,
    tool_calls: Option<Vec<Call>>,
}

#[derive(Deserialize)]
struct Call {
    #[serde(default)]
    index: u64,
    id: Option<String>,
    function: Option<Function>,
}

#[derive(Deserialize)]
struct Function {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct Counts {
    #[serde(default)]
    prompt_tokens: u64,
    #[serde(default)]
    completion_tokens: u64,
    prompt_tokens_details: Option<Details>,
}

#[derive(Deserialize)]
struct Details {
    cached_tokens: Option<u64>,
}

#[derive(Default)]
pub struct Decoder {
    started: HashSet<u64>,
    finish: Option<String>,
    pub usage: Option<Usage>,
}

impl Decoder {
    pub async fn event(&mut self, data: &str, out: &mut Assembler) -> Result<(), Interrupted> {
        if data == "[DONE]" {
            return Ok(());
        }
        let chunk: Chunk =
            serde_json::from_str(data).map_err(|e| Interrupted::Malformed(e.to_string()))?;
        if let Some(error) = chunk.error {
            return Err(Interrupted::Provider(crate::endpoint::explain(&error)));
        }
        if let Some(counts) = chunk.usage {
            let cached = counts
                .prompt_tokens_details
                .and_then(|d| d.cached_tokens)
                .unwrap_or(0);
            self.usage = Some(Usage {
                input: counts.prompt_tokens.saturating_sub(cached),
                output: counts.completion_tokens,
                cache_read: cached,
                cache_write: 0,
            });
        }
        let Some(choice) = chunk.choices.and_then(|choices| choices.into_iter().next()) else {
            return Ok(());
        };
        if let Some(delta) = choice.delta {
            let present = |text: &String| !text.is_empty();
            let reasoning = delta.reasoning_content.filter(present);
            if let Some(text) = reasoning.or(delta.reasoning.filter(present)) {
                out.reasoning(&text).await?;
            }
            out.text(&delta.content.unwrap_or_default()).await?;
            for call in delta.tool_calls.unwrap_or_default() {
                self.call(call, out).await?;
            }
        }
        self.finish = choice.finish_reason.or(self.finish.take());
        Ok(())
    }

    async fn call(&mut self, call: Call, out: &mut Assembler) -> Result<(), Interrupted> {
        let Call {
            index,
            id,
            function,
        } = call;
        let (name, arguments) = function.map_or((None, None), |f| (f.name, f.arguments));
        if self.started.insert(index) {
            let name =
                name.ok_or_else(|| Interrupted::Malformed("a tool call has no name".into()))?;
            let id = id.unwrap_or_else(|| format!("call_{index}"));
            out.tool_call(index, &id, &name).await?;
        }
        out.arguments(index, &arguments.unwrap_or_default()).await
    }

    /// Why the answer ended, or `None` if the provider never said.
    pub fn stop_reason(&self, out: &Assembler) -> Option<StopReason> {
        Some(match self.finish.as_deref()? {
            "length" => StopReason::MaxTokens,
            "content_filter" => StopReason::Refusal,
            // Some servers report "stop" even when the answer is a tool call.
            _ if out.has_tool_calls() => StopReason::ToolUse,
            _ => StopReason::EndTurn,
        })
    }
}
