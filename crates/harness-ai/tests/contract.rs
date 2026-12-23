//! The conformance suite, tried on a correct provider and on broken ones, and the assembler.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod conformance;

use conformance::{Scenario, check};
use harness_ai::{
    Assembler, BoxFuture, Capability, Catalogue, Completion, Content, Event, Interrupted,
    ModelDescriptor, Provider, ProviderError, Request, StopReason, Usage,
};
use serde_json::json;
use tokio::sync::mpsc;

fn model() -> ModelDescriptor {
    let text = r#"
        [[model]]
        id = "test/scripted"
        capabilities = ["tools", "vision", "reasoning", "reasoning_opaque"]
        context_window = 1000
        usd_per_mtok_in = 0
        usd_per_mtok_out = 0
    "#;
    Catalogue::from_toml(text).unwrap().models.remove(0)
}

type Outcome = Result<Completion, ProviderError>;

/// Plays a scenario through the assembler, then lets `sabotage` spoil the outcome.
struct Scripted {
    models: Vec<ModelDescriptor>,
    scenario: Scenario,
    /// Changes an event before it is sent; `None` drops it.
    event: fn(Event) -> Option<Event>,
    outcome: fn(Scenario, Outcome) -> Outcome,
    ignores_closed_channel: bool,
}

async fn play(scenario: Scenario, out: &mut Assembler) -> Result<StopReason, Interrupted> {
    match scenario {
        Scenario::Reasoning => {
            out.reasoning("7 x 143 ").await?;
            out.reasoning("= 1001").await?;
            out.opaque("c2ln");
        }
        Scenario::ToolCalls | Scenario::CutOff => {
            out.tool_call(0, "call_a", "get_weather").await?;
            out.arguments(0, "{\"city\":\"Guwa").await?;
            if scenario == Scenario::CutOff {
                return Ok(StopReason::Aborted);
            }
            out.tool_call(1, "call_b", "get_weather").await?;
            out.arguments(1, "{\"city\":\"Oslo\",").await?;
            out.arguments(0, "hati\",\"unit\":\"C\"}").await?;
            out.arguments(1, "\"unit\":\"C\"}").await?;
            return Ok(StopReason::ToolUse);
        }
        _ => {}
    }
    for piece in ["one", " two", " three"] {
        out.text(piece).await?;
    }
    Ok(StopReason::EndTurn)
}

impl Provider for Scripted {
    fn models(&self) -> &[ModelDescriptor] {
        &self.models
    }

    fn stream<'a>(
        &'a self,
        request: &'a Request,
        events: mpsc::Sender<Event>,
    ) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            if self.scenario == Scenario::RateLimited {
                let limited = Err(ProviderError::RateLimited {
                    status: 429,
                    message: String::new(),
                    retry_after: None,
                });
                return (self.outcome)(self.scenario, limited);
            }
            // The assembler writes to an inner channel, so events can be spoiled on the way out.
            let (inner, mut spoil) = mpsc::channel(1);
            let mut assembler = Assembler::new(request.model.clone(), inner);
            let forward = async move {
                while let Some(event) = spoil.recv().await {
                    if let Some(event) = (self.event)(event)
                        && events.send(event).await.is_err()
                        && !self.ignores_closed_channel
                    {
                        return; // dropping `spoil` tells the assembler
                    }
                }
            };
            let answer = async {
                let stop = play(self.scenario, &mut assembler)
                    .await
                    .unwrap_or(StopReason::Aborted);
                assembler.finish(
                    stop,
                    Some(Usage {
                        input: 5,
                        output: 3,
                        ..Usage::default()
                    }),
                )
            };
            let (completion, ()) = tokio::join!(answer, forward);
            (self.outcome)(self.scenario, Ok(completion))
        })
    }
}

async fn failures(
    event: fn(Event) -> Option<Event>,
    outcome: fn(Scenario, Outcome) -> Outcome,
    ignores_closed_channel: bool,
) -> Vec<String> {
    let model = model();
    check(&model, |scenario| {
        let models = vec![model.clone()];
        Box::new(Scripted {
            models,
            scenario,
            event,
            outcome,
            ignores_closed_channel,
        })
    })
    .await
}

#[tokio::test]
async fn a_correct_provider_passes() {
    assert_eq!(failures(Some, |_, o| o, false).await, Vec::<String>::new());
}

/// Each way of being wrong, and a word the report must contain.
#[tokio::test]
async fn broken_providers_are_caught() {
    fn edit(outcome: Outcome, change: fn(&mut Completion)) -> Outcome {
        outcome.map(|mut completion| {
            change(&mut completion);
            completion
        })
    }
    type Case = (
        &'static str,
        fn(Event) -> Option<Event>,
        fn(Scenario, Outcome) -> Outcome,
    );
    let cases: &[Case] = &[
        (
            "Text",
            |e| {
                if e == (Event::Text {
                    delta: " two".into(),
                }) {
                    None
                } else {
                    Some(e)
                }
            },
            |_, o| o,
        ),
        (
            "Reasoning",
            |e| match e {
                Event::Reasoning { delta } => Some(Event::Text { delta }),
                e => Some(e),
            },
            |_, o| o,
        ),
        (
            "ToolCalls",
            |e| match e {
                Event::ToolCallStarted { .. } => None,
                e => Some(e),
            },
            |_, o| o,
        ),
        (
            "ToolCalls",
            |e| match e {
                Event::ToolCallArguments { id, delta } => Some(Event::ToolCallArguments {
                    id,
                    delta: delta.replace("Oslo", "Rome"),
                }),
                e => Some(e),
            },
            |_, o| o,
        ),
        ("ToolCalls", Some, |_, o| {
            edit(o, |c| {
                for block in &mut c.content {
                    if let Content::ToolCall { id, .. } = block {
                        *id = "same".into();
                    }
                }
            })
        }),
        ("Reasoning", Some, |_, o| {
            edit(o, |c| {
                for block in &mut c.content {
                    if let Content::Reasoning { opaque, .. } = block {
                        *opaque = None;
                    }
                }
            })
        }),
        ("Text", Some, |_, o| edit(o, |c| c.usage = None)),
        ("CutOff", Some, |s, o| {
            if s == Scenario::CutOff {
                edit(o, |c| c.stop_reason = StopReason::ToolUse)
            } else {
                o
            }
        }),
        ("CutOff", Some, |s, o| {
            if s == Scenario::CutOff {
                edit(o, |c| {
                    c.content.push(Content::ToolCall {
                        id: "x".into(),
                        name: "get_weather".into(),
                        arguments: json!({}),
                    })
                })
            } else {
                o
            }
        }),
        ("Vision", Some, |s, o| {
            if s == Scenario::Vision {
                Err(ProviderError::Rejected {
                    status: 400,
                    message: "no images".into(),
                })
            } else {
                o
            }
        }),
        ("RateLimited", Some, |s, o| {
            if s == Scenario::RateLimited {
                Err(ProviderError::Rejected {
                    status: 429,
                    message: "slow down".into(),
                })
            } else {
                o
            }
        }),
    ];
    for (index, (word, event, outcome)) in cases.iter().enumerate() {
        let found = failures(*event, *outcome, false).await;
        assert!(
            found.iter().any(|f| f.contains(word)),
            "case {index} ({word}): {found:?}"
        );
    }
    let found = failures(Some, |_, o| o, true).await;
    assert!(
        found.iter().any(|f| f.contains("closed")),
        "ignored closed channel: {found:?}"
    );
}

#[tokio::test]
async fn unclaimed_capabilities_are_not_tested() {
    let mut model = model();
    model.capabilities.remove(&Capability::Vision);
    let found = check(&model, |scenario| {
        assert_ne!(scenario, Scenario::Vision);
        let models = vec![model.clone()];
        Box::new(Scripted {
            models,
            scenario,
            event: Some,
            outcome: |_, o| o,
            ignores_closed_channel: false,
        })
    })
    .await;
    assert!(found.is_empty(), "{found:?}");
}

fn assembler() -> (Assembler, mpsc::Receiver<Event>) {
    let (send, receive) = mpsc::channel(100);
    (Assembler::new(model().id, send), receive)
}

#[tokio::test]
async fn blocks_keep_their_order_and_interleaved_calls_stay_apart() {
    let (mut out, _events) = assembler();
    out.opaque("blob");
    out.text("a").await.unwrap();
    play(Scenario::ToolCalls, &mut out).await.unwrap();
    out.text("b").await.unwrap();
    let content = out.finish(StopReason::ToolUse, None).content;
    let call = |id: &str, city: &str| Content::ToolCall {
        id: id.into(),
        name: "get_weather".into(),
        arguments: json!({"city": city, "unit": "C"}),
    };
    assert!(
        matches!(&content[0], Content::Reasoning { text, opaque: Some(o) } if text.is_empty() && o.data == "blob")
    );
    assert_eq!(
        content[1..],
        [
            Content::Text { text: "a".into() },
            call("call_a", "Guwahati"),
            call("call_b", "Oslo"),
            Content::Text { text: "b".into() },
        ]
    );
}

#[tokio::test]
async fn an_aborted_answer_keeps_text_but_no_tool_call_even_a_finished_one() {
    let (mut out, _events) = assembler();
    out.text("a").await.unwrap();
    play(Scenario::ToolCalls, &mut out).await.unwrap();
    let content = out.finish(StopReason::Aborted, None).content;
    assert_eq!(content, [Content::Text { text: "a".into() }]);
}

#[tokio::test]
async fn empty_and_invalid_arguments_are_told_apart() {
    let (mut out, _events) = assembler();
    out.tool_call(0, "a", "t").await.unwrap();
    out.tool_call(1, "b", "t").await.unwrap();
    out.arguments(1, "{oops").await.unwrap();
    let content = out.finish(StopReason::ToolUse, None).content;
    let arguments: Vec<_> = content
        .iter()
        .map(|c| {
            if let Content::ToolCall { arguments, .. } = c {
                arguments.clone()
            } else {
                json!(null)
            }
        })
        .collect();
    assert_eq!(arguments, [json!({}), json!("{oops")]);
}

#[tokio::test]
async fn a_dropped_receiver_is_reported() {
    let (mut out, events) = assembler();
    drop(events);
    assert_eq!(out.text("a").await, Err(Interrupted::ConsumerGone));
}

#[tokio::test]
async fn arguments_for_a_call_that_never_started_are_an_error() {
    let (mut out, _events) = assembler();
    assert_eq!(
        out.arguments(7, "{}").await,
        Err(Interrupted::UnknownCall(7))
    );
}
