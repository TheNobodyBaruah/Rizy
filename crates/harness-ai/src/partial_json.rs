//! Reads JSON that is still arriving, so a screen can show tool arguments early.

use serde_json::{Map, Value};

/// Deeper nesting is left out, so hostile input cannot overflow the stack.
const MAX_DEPTH: usize = 128;

/// Returns the object that `text`, a prefix of a JSON object, describes so far.
///
/// An unfinished string is shown as far as it goes. An unfinished key, number or literal is
/// left out, because `12` may yet become `120`. Anything that is not an object gives `{}`.
#[must_use]
pub fn parse(text: &str) -> Value {
    match (Reader { rest: text }).value(0) {
        Some(value @ Value::Object(_)) => value,
        _ => Value::Object(Map::new()),
    }
}

struct Reader<'a> {
    rest: &'a str,
}

impl Reader<'_> {
    /// Skips whitespace, then consumes `token` if it comes next.
    fn eat(&mut self, token: char) -> bool {
        self.rest = self.rest.trim_start();
        let after = self.rest.strip_prefix(token);
        self.rest = after.unwrap_or(self.rest);
        after.is_some()
    }

    fn value(&mut self, depth: usize) -> Option<Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        if self.eat('{') {
            return Some(Value::Object(self.object(depth)));
        }
        if self.eat('[') {
            let mut items = Vec::new();
            while !self.eat(']') {
                let Some(item) = self.value(depth + 1) else {
                    break;
                };
                items.push(item);
                self.eat(',');
            }
            return Some(Value::Array(items));
        }
        if self.eat('"') {
            return self.string().map(|(text, _)| Value::String(text));
        }
        // A number or literal counts only once something after it shows that it is complete.
        let end = self
            .rest
            .find(|c: char| c.is_whitespace() || ",]}".contains(c))?;
        let (scalar, rest) = self.rest.split_at(end);
        self.rest = rest;
        serde_json::from_str(scalar).ok()
    }

    fn object(&mut self, depth: usize) -> Map<String, Value> {
        let mut object = Map::new();
        while !self.eat('}') {
            if !self.eat('"') {
                break;
            }
            let Some((key, true)) = self.string() else {
                break;
            };
            if !self.eat(':') {
                break;
            }
            let Some(value) = self.value(depth + 1) else {
                break;
            };
            object.insert(key, value);
            self.eat(',');
        }
        object
    }

    /// Reads a string after its opening quote; also returns whether its closing quote arrived.
    fn string(&mut self) -> Option<(String, bool)> {
        let mut escaped = false;
        let end = self.rest.find(|c| {
            let closes = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            closes
        });
        let (mut raw, rest) = self.rest.split_at(end.unwrap_or(self.rest.len()));
        self.rest = rest.strip_prefix('"').unwrap_or(rest);
        // The end may cut an escape short; the longest, a surrogate pair, has 12 characters.
        for _ in 0..12 {
            if let Ok(text) = serde_json::from_str(&format!("\"{raw}\"")) {
                return Some((text, end.is_some()));
            }
            raw = &raw[..raw.char_indices().next_back()?.0];
        }
        None
    }
}
