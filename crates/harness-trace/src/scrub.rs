use crate::TraceError;
use harness_ai::{Content, Message, ToolSpec};
use harness_store::secrets;
use regex::Regex;
use serde_json::Value;

/// Removes credentials before anything is hashed or written (FR-5.7). Doing it twice changes
/// nothing, which replays depend on.
#[derive(Debug)]
pub struct Scrubber {
    /// The whole name of a field whose value is secret.
    name: Option<Regex>,
    /// `name: value`, `name=value` and `"name": "value"` in running text, also inside of
    /// quoted JSON.
    pairs: Option<Regex>,
}

impl Scrubber {
    /// `names` are fields whose values are always secret, also with something in front, as in
    /// `my_api_key`.
    pub fn new(names: &[String]) -> Result<Self, TraceError> {
        if names.is_empty() {
            return Ok(Self {
                name: None,
                pairs: None,
            });
        }
        let list: Vec<_> = names
            .iter()
            .map(|n| regex::escape(n).replace('_', "[_-]?"))
            .collect();
        let name = format!(r"(?:[\w-]*[_-])?(?:{})", list.join("|"));
        let value = r#"\\+"(?:[^"\\]|\\[^"])*\\+"|"(?:[^"\\\n]|\\.)*"|'[^'\n]*'|\[[^\]\n]*\]|(?:(?:bearer|basic)\s+)?[^\s"',;}\\]+"#;
        let pairs = format!(r#"(?i)(?P<keep>\b{name}\\*["']?\s*[:=]\s*)(?:{value})"#);
        let compile = |pattern: &str| {
            let invalid = |error| crate::io_error("redact", std::io::Error::other(error));
            Regex::new(pattern).map(Some).map_err(invalid)
        };
        Ok(Self {
            name: compile(&format!("(?i)^{name}$"))?,
            pairs: compile(&pairs)?,
        })
    }

    pub fn text(&self, text: &str) -> String {
        let clean = secrets::redact(text);
        match &self.pairs {
            Some(pairs) => {
                let hidden = format!("${{keep}}{}", secrets::REDACTED);
                pairs.replace_all(&clean, hidden).into_owned()
            }
            None => clean.into_owned(),
        }
    }

    pub fn value(&self, value: &Value) -> Value {
        self.walk(value, self.name.as_ref())
    }

    /// In a schema, a field called `token` describes a token and is none.
    pub fn tools(&self, tools: &[ToolSpec]) -> Vec<ToolSpec> {
        let clean = tools.iter().map(|tool| ToolSpec {
            name: tool.name.clone(),
            description: self.text(&tool.description),
            input_schema: self.walk(&tool.input_schema, None),
        });
        clean.collect()
    }

    fn walk(&self, value: &Value, secret: Option<&Regex>) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => items.iter().map(|item| self.walk(item, secret)).collect(),
            Value::Object(fields) => {
                let clean = fields.iter().map(|(name, value)| {
                    let is_secret = secret.is_some_and(|secret| secret.is_match(name));
                    let value = if is_secret {
                        secrets::REDACTED.into()
                    } else {
                        self.walk(value, secret)
                    };
                    (self.text(name), value)
                });
                Value::Object(clean.collect())
            }
            other => other.clone(),
        }
    }

    /// Signatures and encrypted reasoning stay exactly as they are.
    pub fn message(&self, message: &Message) -> Message {
        let mut message = message.clone();
        for content in &mut message.content {
            match content {
                Content::Text { text } | Content::Reasoning { text, .. } => *text = self.text(text),
                Content::ToolCall { arguments, .. } => *arguments = self.value(arguments),
                Content::ToolResult { output, .. } => *output = self.text(output),
                Content::Image { .. } => {}
            }
        }
        message
    }
}
