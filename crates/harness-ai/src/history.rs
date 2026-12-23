use crate::{Content, Message, ModelId, Role};
use harness_types::ContentHash;
use std::collections::HashMap;

/// Rewrites a conversation so that `target` will accept it, leaving the original untouched
/// (FR-2.5).
///
/// In messages written by another model, reasoning is removed, because its signature means
/// nothing elsewhere, and tool-call identifiers are replaced if they use characters or lengths
/// that some providers refuse. Messages `target` wrote itself are passed back exactly.
#[must_use]
pub fn compile(messages: &[Message], target: &ModelId) -> Vec<Message> {
    let mut renamed: HashMap<&str, String> = HashMap::new();
    let mut compiled = Vec::with_capacity(messages.len());
    for message in messages {
        let foreign = message.role == Role::Assistant && message.model.as_ref() != Some(target);
        let mut content = Vec::with_capacity(message.content.len());
        for block in &message.content {
            content.push(match block {
                Content::Reasoning { .. } if foreign => continue,
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    renamed.remove(id.as_str());
                    let mut new = id.clone();
                    if foreign && !portable(id) {
                        new = translate(id);
                        renamed.insert(id, new.clone());
                    }
                    Content::ToolCall {
                        id: new,
                        name: name.clone(),
                        arguments: arguments.clone(),
                    }
                }
                Content::ToolResult {
                    call_id,
                    output,
                    is_error,
                } => Content::ToolResult {
                    call_id: renamed.get(call_id.as_str()).unwrap_or(call_id).clone(),
                    output: output.clone(),
                    is_error: *is_error,
                },
                other => other.clone(),
            });
        }
        if !content.is_empty() {
            compiled.push(Message {
                content,
                ..message.clone()
            });
        }
    }
    compiled
}

fn portable(id: &str) -> bool {
    (1..=40).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Derived from the identifier, so that every request repeats it and prompt caches still match.
fn translate(id: &str) -> String {
    let hash = ContentHash::of(id.as_bytes()).to_string();
    let hex = hash.rsplit(':').next().unwrap_or_default();
    format!("call_{}", &hex[..32])
}
