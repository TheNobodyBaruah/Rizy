//! The suite every provider adapter must pass (FR-2.1).
//!
//! An adapter supplies a provider for each [`Scenario`], normally one that replays a recording
//! of the request [`Scenario::request`] builds. [`check`] returns what it got wrong.

#![allow(dead_code, reason = "each test binary uses a different part")]

pub mod transport;

use harness_ai::{
    Capability, Completion, Content, Event, Message, ModelDescriptor, ModelId, Provider,
    ProviderError, Request, Role, StopReason, ToolSpec, partial_json,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};

/// A situation every adapter must handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scenario {
    /// A plain answer, in several pieces.
    Text,
    /// An answer with reasoning before it.
    Reasoning,
    /// Two tool calls whose arguments arrive in fragments.
    ToolCalls,
    /// A question about an image.
    Vision,
    /// The connection drops in the middle of a tool call's arguments.
    CutOff,
    /// The provider answers "too many requests".
    RateLimited,
}

impl Scenario {
    /// All scenarios.
    pub const ALL: [Self; 6] = [
        Self::Text,
        Self::Reasoning,
        Self::ToolCalls,
        Self::Vision,
        Self::CutOff,
        Self::RateLimited,
    ];

    /// What a model must claim for the scenario to apply to it.
    pub fn needs(self) -> Option<Capability> {
        match self {
            Self::Text | Self::RateLimited => None,
            Self::Reasoning => Some(Capability::Reasoning),
            Self::ToolCalls | Self::CutOff => Some(Capability::Tools),
            Self::Vision => Some(Capability::Vision),
        }
    }

    /// Whether `model` can and should be recorded in this scenario. The others are derived: a
    /// cut-off from a recorded tool call, a rate limit from its status code.
    pub fn is_recorded(self, model: &ModelDescriptor) -> bool {
        !matches!(self, Self::CutOff | Self::RateLimited)
            && self
                .needs()
                .is_none_or(|needed| model.capabilities.contains(&needed))
    }

    /// The request to record and replay.
    pub fn request(self, model: &ModelDescriptor) -> Request {
        let text = |text: &str| Content::Text { text: text.into() };
        let content = match self {
            Self::Text | Self::RateLimited => vec![text("Count from one to twenty in words.")],
            Self::Reasoning => vec![text("Is 1001 prime? Think it through, then answer.")],
            Self::ToolCalls | Self::CutOff => {
                vec![text(
                    "Look up the weather in Guwahati and in Oslo, both in one step.",
                )]
            }
            Self::Vision => vec![
                text("What colour is this image?"),
                Content::Image {
                    media_type: "image/png".into(),
                    data: RED_PIXEL.into(),
                },
            ],
        };
        let tools = match self.needs() {
            Some(Capability::Tools) => vec![ToolSpec {
                name: "get_weather".into(),
                description: "Current weather in a city.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {"city": {"type": "string"}, "unit": {"type": "string"}},
                    "required": ["city", "unit"]
                }),
            }],
            _ => vec![],
        };
        Request {
            model: model.id.clone(),
            system: None,
            messages: vec![Message {
                role: Role::User,
                model: None,
                content,
            }],
            tools,
            max_output_tokens: 4096,
        }
    }
}

const RED_PIXEL: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";

type Outcome = Result<Completion, ProviderError>;

/// Runs every scenario that applies to `model`; returns one line per broken rule.
pub async fn check(
    model: &ModelDescriptor,
    provider: impl Fn(Scenario) -> Box<dyn Provider>,
) -> Vec<String> {
    let mut failures = Vec::new();
    for scenario in Scenario::ALL {
        if scenario
            .needs()
            .is_some_and(|needed| !model.capabilities.contains(&needed))
        {
            continue;
        }
        let request = scenario.request(model);
        let found = match run(
            &*provider(scenario),
            &request,
            true,
            Duration::from_secs(10),
        )
        .await
        {
            None => vec!["no answer within ten seconds".into()],
            Some((events, outcome)) => judge(scenario, model, &events, outcome),
        };
        failures.extend(
            found
                .into_iter()
                .map(|problem| format!("{scenario:?}: {problem}")),
        );
    }
    let request = Scenario::Text.request(model);
    let outcome = run(
        &*provider(Scenario::Text),
        &request,
        false,
        Duration::from_secs(10),
    )
    .await;
    if !matches!(outcome, Some((_, Ok(c))) if c.stop_reason == StopReason::Aborted) {
        failures.push("Text: a closed event channel must abort the answer".into());
    }
    failures
}

/// Models seen to send each tool call's arguments in one piece. Everywhere else, arguments that
/// arrive in one piece mean the adapter is holding them back. Joining fragments is still tested
/// for each wire format in `tests/adapters.rs`.
const SENDS_WHOLE_ARGUMENTS: &[&str] = &["nvidia/thinkingmachines/inkling-2-mini"];

/// Where the recording of `scenario` belongs.
pub fn recording_path(model: &ModelId, scenario: Scenario) -> PathBuf {
    let name = format!("{model}.{scenario:?}.json")
        .to_lowercase()
        .replace('/', "_");
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/recordings")
        .join(name)
}

/// Runs one scenario against the real provider, which may be slow.
pub async fn check_live(
    scenario: Scenario,
    model: &ModelDescriptor,
    provider: &dyn Provider,
) -> Result<Vec<String>, String> {
    let limit = Duration::from_secs(600);
    match run(provider, &scenario.request(model), true, limit).await {
        None => Err(format!(
            "no complete answer within {} seconds",
            limit.as_secs()
        )),
        Some((_, Err(error))) => Err(error.to_string()),
        Some((events, outcome)) => Ok(judge(scenario, model, &events, outcome)),
    }
}

/// Streams one request. With room for a single event, a provider that batches would deadlock
/// or fail, so finishing proves that it pushes events as they arrive.
async fn run(
    provider: &dyn Provider,
    request: &Request,
    listen: bool,
    limit: Duration,
) -> Option<(Vec<Event>, Outcome)> {
    let (send, mut receive) = mpsc::channel(1);
    let collect = async move {
        let mut events = Vec::new();
        while listen && let Some(event) = receive.recv().await {
            events.push(event);
        }
        events
    };
    let both = async { tokio::join!(collect, provider.stream(request, send)) };
    timeout(limit, both).await.ok()
}

fn judge(
    scenario: Scenario,
    model: &ModelDescriptor,
    events: &[Event],
    outcome: Outcome,
) -> Vec<String> {
    if scenario == Scenario::RateLimited {
        return match outcome {
            Err(ProviderError::RateLimited { .. }) => vec![],
            other => vec![format!("expected a rate limit error, got {other:?}")],
        };
    }
    let completion = match outcome {
        Ok(completion) => completion,
        Err(error) => return vec![format!("failed: {error}")],
    };
    let mut found = Vec::new();
    let mut expect = |ok: bool, problem: &str| {
        if !ok {
            found.push(problem.to_owned());
        }
    };

    let expected_stop = match scenario {
        Scenario::ToolCalls => StopReason::ToolUse,
        Scenario::CutOff => StopReason::Aborted,
        _ => StopReason::EndTurn,
    };
    expect(completion.stop_reason == expected_stop, "wrong stop reason");
    expect(
        scenario == Scenario::CutOff || completion.usage.is_some(),
        "no token usage",
    );

    let (mut text, mut reasoning) = (String::new(), String::new());
    let mut text_events = 0;
    let mut calls: HashMap<&str, (&str, String)> = HashMap::new();
    for event in events {
        match event {
            Event::Text { delta } => {
                text.push_str(delta);
                text_events += 1;
            }
            Event::Reasoning { delta } => reasoning.push_str(delta),
            Event::ToolCallStarted { id, name } => {
                let new = calls.insert(id, (name, String::new())).is_none();
                expect(new, "two tool calls share an identifier");
            }
            Event::ToolCallArguments { id, delta } => match calls.get_mut(id.as_str()) {
                None => expect(false, "arguments arrived before their tool call started"),
                Some((_, json)) => {
                    json.push_str(delta);
                    let shown = partial_json::parse(json);
                    expect(shown.is_object(), "partial arguments are not an object");
                }
            },
        }
    }

    let (mut full_text, mut full_reasoning) = (String::new(), String::new());
    let mut finished = 0;
    let mut signed = false;
    for block in &completion.content {
        match block {
            Content::Text { text } => full_text.push_str(text),
            Content::Reasoning { text, opaque } => {
                full_reasoning.push_str(text);
                signed |= opaque
                    .as_ref()
                    .is_some_and(|o| o.issuer == model.id && !o.data.is_empty());
            }
            Content::ToolCall {
                id,
                name,
                arguments,
            } => {
                finished += 1;
                let streamed = calls.remove(id.as_str()).is_some_and(|(n, json)| {
                    n == name && serde_json::from_str::<Value>(&json).is_ok_and(|v| v == *arguments)
                });
                expect(streamed, "a tool call differs from its events");
                expect(arguments.is_object(), "tool arguments are not an object");
            }
            Content::Image { .. } | Content::ToolResult { .. } => {
                expect(false, "an answer cannot contain this kind of block");
            }
        }
    }
    expect(
        text == full_text,
        "the text events do not add up to the answer",
    );
    expect(
        reasoning == full_reasoning,
        "the reasoning events do not add up to the reasoning",
    );

    let fragments = events
        .iter()
        .filter(|e| matches!(e, Event::ToolCallArguments { .. }))
        .count();
    match scenario {
        Scenario::Text => expect(text_events > 1, "the text did not arrive in pieces"),
        Scenario::Reasoning => {
            expect(!full_reasoning.is_empty() || signed, "no reasoning");
            expect(!full_text.is_empty(), "no answer besides the reasoning");
            let opaque = model.capabilities.contains(&Capability::ReasoningOpaque);
            expect(signed || !opaque, "the reasoning signature is missing");
        }
        Scenario::ToolCalls => {
            expect(finished == 2, "expected two tool calls");
            expect(
                calls.is_empty(),
                "a streamed tool call is missing from the answer",
            );
            if SENDS_WHOLE_ARGUMENTS.contains(&&*model.id.to_string()) {
                let whole = fragments == finished;
                expect(
                    whole,
                    "arguments now arrive in fragments: update SENDS_WHOLE_ARGUMENTS",
                );
            } else {
                expect(
                    fragments > finished,
                    "the arguments did not arrive in fragments",
                );
            }
        }
        Scenario::Vision => expect(!full_text.is_empty(), "no answer about the image"),
        Scenario::CutOff => {
            expect(finished == 0, "a tool call survived a broken stream");
            expect(fragments > 0, "the stream was not cut inside a tool call");
        }
        Scenario::RateLimited => {}
    }
    found
}
