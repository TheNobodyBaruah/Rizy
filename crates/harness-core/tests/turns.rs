//! Events, the turn loop and tool batches (FR-1.1 to FR-1.3).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{Content, Event, ProviderError, StopReason};
use harness_core::{EventKind, Outcome, RunOptions, SetupError};
use harness_ext::{ToolFault, ToolOutput};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

#[tokio::test]
async fn a_prompt_becomes_calls_results_and_an_answer() {
    let mut rig = rig(
        vec![Step::Calls(vec![("echo", n(1))]), Step::Say("one")],
        vec![echo()],
    );
    assert_eq!(rig.run("go").await, Outcome::Done);
    assert_eq!(
        rig.transcript(),
        [
            "user: go",
            "reasoning",
            "call: echo",
            "result: 1",
            "model: one"
        ]
    );
    assert_valid(rig.agent.history());
    let events = rig.drain();
    assert_settled_once(&events);
    let root = events[0].agent;
    assert!(events.iter().all(|e| e.agent == root && e.depth == 0));
    let told: String = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::Model(Event::Text { delta }) => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(told, "one");
}

#[tokio::test]
async fn a_model_gets_its_own_reasoning_back_unchanged() {
    let mut rig = rig(vec![Step::Calls(vec![("echo", n(1))])], vec![echo()]);
    rig.run("go").await;
    let model = rig.provider.request(0).model;
    let sent = &rig.provider.request(1).messages[1];
    assert_eq!(
        sent.model.as_ref(),
        Some(&model),
        "otherwise it would be stripped as foreign"
    );
    let opaque = Some(signature(&model));
    assert_eq!(
        sent.content[0],
        Content::Reasoning {
            text: "hm".into(),
            opaque
        }
    );
}

#[tokio::test]
async fn earlier_messages_and_tools_never_change_between_requests() {
    let calls = || Step::Calls(vec![("echo", n(1))]);
    let mut rig = rig(vec![calls(), calls(), calls()], vec![echo()]);
    rig.run("go").await;
    rig.run("again").await;
    for index in 1..rig.provider.count() {
        let (before, after) = (rig.provider.request(index - 1), rig.provider.request(index));
        assert!(after.messages.starts_with(&before.messages));
        assert_eq!((after.system, after.tools), (before.system, before.tools));
    }
}

#[tokio::test(start_paused = true)]
async fn a_slow_consumer_holds_the_model_back() {
    let calls = (0..50).map(|i| ("echo", n(i))).collect();
    let provider = scripted(vec![Step::Calls(calls)]);
    let mut config = harness_core::Config::new(router(""), vec![provider.clone()]);
    config.tools = vec![Arc::new(echo())];
    let (send, mut events) = tokio::sync::mpsc::channel(4);
    let mut agent = harness_core::Agent::new(config, send).unwrap();
    let run =
        tokio::spawn(async move { agent.run(Some("go".into()), RunOptions::default()).await });
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        !run.is_finished() && provider.count() == 1,
        "the run went on without its reader"
    );
    assert_eq!(events.len(), 4);
    let mut received = Vec::new();
    while let Some(event) = events.recv().await {
        received.push(event);
    }
    assert_eq!(run.await.unwrap().outcome, Outcome::Done);
    assert_settled_once(&received);
}

#[tokio::test(start_paused = true)]
async fn progress_arrives_while_the_tool_is_still_running() {
    let slow = fake("slow", |_, context| async move {
        for second in 0..60 {
            context.report(format!("second {second}")).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Ok(ToolOutput::text("ready"))
    });
    let mut rig = rig(vec![Step::Calls(vec![("slow", n(0))])], vec![slow]);
    let start = Instant::now();
    let mut events = std::mem::replace(&mut rig.events, tokio::sync::mpsc::channel(1).1);
    let reader = tokio::spawn(async move {
        let mut seen = Vec::new();
        while let Some(event) = events.recv().await {
            match event.kind {
                EventKind::ToolProgress { text, .. } => {
                    seen.push((start.elapsed().as_secs(), text))
                }
                EventKind::Settled { .. } => break,
                _ => {}
            }
        }
        seen
    });
    rig.run("go").await;
    let seen = reader.await.unwrap();
    let expected: Vec<_> = (0..60).map(|s| (s, format!("second {s}"))).collect();
    assert_eq!(seen, expected);
}

#[tokio::test]
async fn bad_calls_are_answered_without_running_anything() {
    let log = Log::default();
    let calls = vec![
        ("sleep", serde_json::json!({"n": "many"})),
        ("missing", n(1)),
        ("sleep", serde_json::json!({})),
    ];
    let mut rig = rig(
        vec![Step::Calls(calls), Step::BadJson("sleep")],
        vec![sleeper("sleep", &log)],
    );
    assert_eq!(rig.run("go").await, Outcome::Done);
    assert!(
        log.entries().is_empty(),
        "a tool ran with arguments it does not accept"
    );
    let transcript = rig.transcript();
    let errors: Vec<_> = transcript
        .iter()
        .filter(|line| line.starts_with("error"))
        .collect();
    assert_eq!(errors.len(), 4, "{transcript:#?}");
    assert!(
        errors[0].contains("/n") && errors[0].contains("integer"),
        "{}",
        errors[0]
    );
    assert!(
        errors[1].contains("missing") && errors[1].contains("sleep"),
        "{}",
        errors[1]
    );
    assert!(
        errors[2].contains("\"n\"") && errors[2].contains("required"),
        "{}",
        errors[2]
    );
    assert!(errors[3].contains("not valid JSON"), "{}", errors[3]);
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn a_loop_that_never_ends_hits_the_cap() {
    let steps = (0..100)
        .map(|_| Step::Calls(vec![("echo", n(1))]))
        .collect();
    let mut rig = rig_with(steps, vec![echo()], "", |config| {
        config.limits.max_turns = 5
    });
    assert_eq!(rig.run("go").await, Outcome::TurnLimit);
    assert_eq!(rig.provider.count(), 5);
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn every_way_to_end_has_its_own_outcome() {
    for (step, expected) in [
        (Step::Stop(StopReason::MaxTokens), Outcome::OutputLimit),
        (Step::Stop(StopReason::Refusal), Outcome::Declined),
        (
            Step::Fail(ProviderError::ContextOverflow("long".into())),
            Outcome::ContextOverflow,
        ),
    ] {
        let mut rig = rig(vec![step], vec![]);
        assert_eq!(rig.run("go").await, expected);
        assert_settled_once(&rig.drain());
    }
    for step in [
        Step::Cut("half"),
        Step::Fail(ProviderError::Unauthorized("no".into())),
    ] {
        let mut rig = rig(vec![step], vec![]);
        assert!(matches!(rig.run("go").await, Outcome::Failed { .. }));
        assert_eq!(rig.provider.count(), 1, "not worth repeating");
    }
}

#[tokio::test(start_paused = true)]
async fn a_busy_provider_is_asked_again_on_the_same_model() {
    let busy = |seconds: Option<u64>| {
        let retry_after = seconds.map(Duration::from_secs);
        Step::Fail(ProviderError::RateLimited {
            status: 429,
            message: "slow".into(),
            retry_after,
        })
    };
    let mut rig = rig(vec![busy(Some(7)), busy(None), Step::Say("hi")], vec![]);
    let start = Instant::now();
    assert_eq!(rig.run("go").await, Outcome::Done);
    assert!(
        start.elapsed() >= Duration::from_secs(8),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(rig.provider.request(0), rig.provider.request(2));
    let retries = rig
        .drain()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Retrying { .. }))
        .count();
    assert_eq!(retries, 2);

    let mut rig = common::rig((0..50).map(|_| busy(None)).collect(), vec![]);
    let Outcome::Failed { reason } = rig.run("go").await else {
        panic!()
    };
    assert!(reason.contains("slow"), "{reason}");
    assert_eq!(rig.provider.count(), 4);
}

#[tokio::test(start_paused = true)]
async fn independent_calls_overlap_and_results_keep_the_models_order() {
    let log = Log::default();
    let calls = vec![("sleep", n(300)), ("sleep", n(100)), ("sleep", n(200))];
    let mut rig = rig(vec![Step::Calls(calls)], vec![sleeper("sleep", &log)]);
    let start = Instant::now();
    rig.run("go").await;
    assert!(
        start.elapsed() < Duration::from_millis(350),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(
        log.entries(),
        ["+300", "+100", "+200", "-100", "-200", "-300"]
    );
    assert_eq!(
        &rig.transcript()[5..8],
        ["result: 300", "result: 100", "result: 200"]
    );
}

#[tokio::test(start_paused = true)]
async fn calls_that_share_a_resource_or_run_alone_never_overlap() {
    let log = Log::default();
    let mut write = sleeper("write", &log);
    write.resource = Some("/same/path");
    let calls = vec![("write", n(30)), ("write", n(20)), ("sleep", n(5))];
    let mut shared = rig(
        vec![Step::Calls(calls)],
        vec![write, sleeper("sleep", &log)],
    );
    shared.run("go").await;
    assert_eq!(log.entries(), ["+30", "+5", "-5", "-30", "+20", "-20"]);

    let log = Log::default();
    let mut alone = sleeper("alone", &log);
    alone.exclusive = true;
    let calls = vec![
        ("sleep", n(30)),
        ("alone", n(20)),
        ("sleep", n(10)),
        ("sleep", n(11)),
    ];
    let mut rig = rig(
        vec![Step::Calls(calls)],
        vec![alone, sleeper("sleep", &log)],
    );
    rig.run("go").await;
    assert_eq!(
        log.entries(),
        ["+30", "-30", "+20", "-20", "+10", "+11", "-10", "-11"]
    );
}

#[tokio::test]
async fn a_failing_or_crashing_tool_leaves_its_siblings_alone() {
    let fails = fake("fails", |_, _| async {
        Ok(ToolOutput::error("no such row"))
    });
    let crashes = fake("crashes", |_, _| async { panic!("a bug in the tool") });
    let calls = vec![("fails", n(1)), ("crashes", n(1)), ("echo", n(3))];
    let mut rig = rig(vec![Step::Calls(calls)], vec![fails, crashes, echo()]);
    assert_eq!(rig.run("go").await, Outcome::Done);
    let transcript = rig.transcript();
    assert_eq!(transcript[5], "error: no such row");
    assert!(transcript[6].starts_with("error: ") && transcript[6].contains("crashed"));
    assert_eq!(transcript[7], "result: 3");
}

#[tokio::test]
async fn a_broken_connection_to_a_tool_ends_the_run_with_a_valid_history() {
    let broken = fake("broken", |_, _| async {
        Err(ToolFault("server went away".into()))
    });
    let mut rig = rig(
        vec![Step::Calls(vec![("broken", n(1)), ("echo", n(2))])],
        vec![broken, echo()],
    );
    let Outcome::Failed { reason } = rig.run("go").await else {
        panic!()
    };
    assert!(
        reason.contains("broken") && reason.contains("server went away"),
        "{reason}"
    );
    assert_eq!(rig.provider.count(), 1);
    assert!(rig.transcript().contains(&"result: 2".to_string()));
    assert_valid(rig.agent.history());
}

#[test]
fn unusable_tools_are_rejected_at_setup() {
    let build = |tools: Vec<Arc<dyn harness_ext::Tool>>| {
        let mut config = harness_core::Config::new(router(""), vec![]);
        config.tools = tools;
        harness_core::Agent::new(config, tokio::sync::mpsc::channel(1).0).err()
    };
    let twice = build(vec![Arc::new(echo()), Arc::new(echo())]);
    assert!(matches!(twice, Some(SetupError::DuplicateTool(name)) if name == "echo"));
}

#[tokio::test(start_paused = true)]
async fn a_request_that_may_have_been_answered_is_not_repeated() {
    let unreachable = || Step::Fail(ProviderError::Unreachable("refused".into()));
    let mut again = rig(vec![unreachable()], vec![]);
    assert_eq!(again.run("go").await, Outcome::Done);
    // It arrived, so the provider may be working on it and charging for it.
    let mut silent = rig(
        vec![Step::Fail(ProviderError::NoReply("timed out".into()))],
        vec![],
    );
    assert!(matches!(silent.run("go").await, Outcome::Failed { .. }));
    assert_eq!(silent.provider.count(), 1);
}

#[tokio::test(start_paused = true)]
async fn reading_waits_for_an_earlier_change_but_not_for_another_reader() {
    let log = Log::default();
    let write = Fake {
        resource: Some("a"),
        ..sleeper("write", &log)
    };
    let read = Fake {
        reads: Some("a"),
        ..sleeper("read", &log)
    };
    let calls = vec![("write", n(30)), ("read", n(20)), ("read", n(10))];
    let mut rig = rig(vec![Step::Calls(calls)], vec![write, read]);
    rig.run("go").await;
    assert_eq!(log.entries(), ["+30", "-30", "+20", "+10", "-10", "-20"]);
}
