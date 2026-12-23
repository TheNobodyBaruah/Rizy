//! Measuring and shortening the conversation (FR-4.3).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{BoxFuture, Content, Message, ProviderError, Usage};
use harness_core::{
    Agent, Compactor, Config, ContextView, EventKind, Moment, Outcome, SessionLog, Summarizer,
    route::DataClass,
};
use harness_ext::ToolOutput;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

/// Notes the size it is told and never shortens anything.
#[derive(Default)]
struct Sizes(Mutex<Vec<(Moment, u64)>>);

impl Compactor for Sizes {
    fn compact<'a>(
        &'a self,
        moment: Moment,
        view: &'a ContextView<'a>,
    ) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        self.0.lock().unwrap().push((moment, view.tokens));
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn the_size_is_what_the_provider_reported_plus_what_came_after() {
    let sizes = Arc::new(Sizes::default());
    // Each answer reports 10 tokens in and 1000 out; its result is "7".
    let steps = vec![Step::Say("a"), Step::Calls(vec![("echo", n(7))])];
    let mut rig = rig_with(steps, vec![echo()], "", |c| {
        c.compactor = Some(sizes.clone())
    });
    rig.run("go").await;
    rig.run("more").await;
    let seen = sizes.0.lock().unwrap().clone();
    assert_eq!(seen[0], (Moment::AfterTurn, 1010));
    assert_eq!(seen[1], (Moment::BeforePrompt, 1010));
    assert_eq!(
        seen[2],
        (Moment::AfterTurn, 1011),
        "only the tool result is estimated"
    );
}

#[tokio::test]
async fn a_broken_answer_does_not_count_as_a_measurement() {
    let sizes = Arc::new(Sizes::default());
    let steps = vec![Step::Say("a"), Step::Cut("half")];
    let mut rig = rig_with(steps, vec![], "", |c| c.compactor = Some(sizes.clone()));
    rig.run("go").await;
    rig.run("more").await;
    rig.run("again").await;
    let seen = sizes.0.lock().unwrap().clone();
    // 1010 measured, then "more" and "half" at 2.5 bytes per token.
    assert_eq!(seen[2], (Moment::BeforePrompt, 1010 + 2 + 2));
}

/// An agent whose tools read and write files, with the real compactor.
fn working(steps: Vec<Step>, change: impl FnOnce(&mut Config)) -> (Rig, Arc<Scripted>) {
    let mut provider = scripted(steps);
    // Large enough to call for compaction after every answer.
    Arc::get_mut(&mut provider).unwrap().usage = Usage {
        input: 90_000,
        output: 100,
        ..Usage::default()
    };
    let mut config = Config::new(router(""), vec![provider.clone()]);
    let reads = Fake {
        reads: Some("paper.txt"),
        ..fake("read", |_, _| async { Ok(ToolOutput::text("text")) })
    };
    let writes = Fake {
        resource: Some("notes.md"),
        ..fake("write", |_, _| async { Ok(ToolOutput::text("ok")) })
    };
    let fails = Fake {
        reads: Some("absent.txt"),
        ..fake("fails", |_, _| async { Ok(ToolOutput::error("no")) })
    };
    config.tools = vec![Arc::new(reads), Arc::new(writes), Arc::new(fails)];
    change(&mut config);
    config.compactor = Some(Arc::new(Summarizer::new(&config)));
    let (send, events) = mpsc::channel(10_000);
    let agent = Agent::new(config, send).unwrap();
    (
        Rig {
            handle: agent.handle(),
            agent,
            events,
            provider: provider.clone(),
        },
        provider,
    )
}

fn texts(messages: &[Message]) -> String {
    transcript(messages).join("\n")
}

#[tokio::test]
async fn files_are_remembered_across_nested_compactions() {
    let steps = vec![
        Step::Calls(vec![("read", n(1)), ("fails", n(1))]),
        Step::Say("SUMMARY ONE"),
        Step::Calls(vec![("write", n(1))]),
        Step::Say("SUMMARY TWO"),
        Step::Say("finished"),
        Step::Say("SUMMARY THREE"),
    ];
    let (mut rig, provider) = working(steps, |_| {});
    assert_eq!(rig.run(&"go ".repeat(500)).await, Outcome::Done);
    let compactions = rig
        .drain()
        .iter()
        .filter(|e| matches!(e.kind, EventKind::Compacted { .. }))
        .count();
    assert_eq!(compactions, 3);
    let last = texts(&provider.request(4).messages);
    assert!(
        last.contains("SUMMARY TWO") && !last.contains("SUMMARY ONE"),
        "{last}"
    );
    assert!(
        last.contains("paper.txt") && last.contains("notes.md"),
        "{last}"
    );
    assert!(!last.contains("absent.txt"), "a failed read is not a read");
    assert_valid(&provider.request(4).messages);
    assert_valid(rig.agent.history());
    assert!(
        texts(rig.agent.history()).contains("go go"),
        "the history is whole"
    );
    // Its past changed, so signed reasoning would be rejected.
    let reasoning = |m: &Message| {
        m.content
            .iter()
            .any(|c| matches!(c, Content::Reasoning { .. }))
    };
    assert!(!provider.request(2).messages.iter().any(reasoning));
    assert!(rig.agent.history().iter().any(reasoning));
}

#[tokio::test]
async fn the_summary_obeys_the_data_class_and_the_budget() {
    let prompt = "secret ".repeat(300);
    let policy = "[[rule]]\nname = \"private\"\ndata_class = [\"proprietary\"]\nstage = [\"compaction\"]\nlocal_only = true\n";
    let (mut rig, provider) = working(vec![Step::Say("a")], |config| {
        config.router = router(policy);
        config.data_class = Some(DataClass::Proprietary);
    });
    assert_eq!(rig.run(&prompt).await, Outcome::Done);
    assert_eq!(
        provider.count(),
        1,
        "protected data went to a model that is not local"
    );
    let failed = rig.drain().into_iter().find_map(|e| match e.kind {
        EventKind::CompactionFailed { reason, .. } => Some(reason),
        _ => None,
    });
    assert!(failed.unwrap().contains("private"));

    let (mut rig, _) = working(vec![Step::Say("a"), Step::Say("SUMMARY")], |_| {});
    let report = rig
        .agent
        .run(Some(prompt.as_str().into()), Default::default())
        .await;
    assert!(
        report.spend.by_stage["compaction"] > 0.0,
        "{:?}",
        report.spend
    );
}

#[tokio::test]
async fn an_overflow_is_summarised_and_the_prompt_kept() {
    let overflow = Step::Fail(ProviderError::ContextOverflow("long".into()));
    let mut steps = vec![Step::Say("a"), Step::Say("SUMMARY 0")];
    steps.extend([overflow, Step::Say("SUMMARY 1"), Step::Say("b")]);
    let (mut rig, provider) = working(steps, |_| {});
    rig.run(&"first ".repeat(300)).await;
    assert_eq!(rig.run("second").await, Outcome::Done);
    let sent = texts(&provider.request(provider.count() - 2).messages);
    assert!(
        sent.contains("SUMMARY") && sent.ends_with("user: second"),
        "{sent}"
    );
}

#[tokio::test]
async fn a_failed_summary_changes_nothing() {
    let (mut rig, provider) = working(vec![Step::Say("a"), Step::Cut("SUMM")], |_| {});
    let prompt = "go ".repeat(500);
    assert_eq!(rig.run(&prompt).await, Outcome::Done);
    assert!(
        rig.drain()
            .iter()
            .any(|e| matches!(e.kind, EventKind::CompactionFailed { .. }))
    );
    assert_eq!(provider.count(), 2);
}

#[tokio::test]
async fn a_shortened_conversation_is_still_short_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let open = |path: &Path, steps| {
        let log = if path.exists() {
            SessionLog::open(path)
        } else {
            SessionLog::create(path)
        };
        let (rig, provider) = working(steps, |_| {});
        drop(rig);
        let mut config = Config::new(router(""), vec![provider.clone()]);
        config.compactor = Some(Arc::new(Summarizer::new(&config)));
        (
            Agent::with_session(config, log.unwrap(), mpsc::channel(1000).0).unwrap(),
            provider,
        )
    };
    let (mut agent, _) = open(&path, vec![Step::Say("a"), Step::Say("SUMMARY")]);
    agent
        .run(Some("go ".repeat(500).as_str().into()), Default::default())
        .await;
    drop(agent);
    let (mut agent, provider) = open(&path, vec![]);
    assert!(
        texts(agent.history()).contains("go go"),
        "the stored history is whole"
    );
    agent.run(Some("next".into()), Default::default()).await;
    let sent = texts(&provider.request(0).messages);
    assert!(
        sent.contains("SUMMARY") && !sent.contains("go go"),
        "{sent}"
    );
}

#[tokio::test]
async fn a_request_abandoned_midway_is_charged() {
    let ledger = harness_core::Ledger::for_policy(&router(""));
    let shared = ledger.clone();
    let mut rig = rig_with(vec![Step::Hold(Part::Text)], vec![], "", |config| {
        config.limits.max_output_tokens = 1000;
        config.ledger = shared;
    });
    let run = rig.run("go");
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), run)
            .await
            .is_err()
    );
    assert!(
        (ledger.spend().total_usd - 0.1).abs() < 1e-9,
        "{:?}",
        ledger.spend()
    );
}

#[tokio::test]
async fn a_long_new_prompt_is_never_summarised() {
    let overflow = Step::Fail(ProviderError::ContextOverflow("long".into()));
    let steps = vec![
        Step::Say("a"),
        Step::Cut("no"),
        overflow,
        Step::Say("SUMMARY"),
        Step::Say("b"),
    ];
    let (mut rig, provider) = working(steps, |_| {});
    rig.run("first").await;
    // The attempt before the prompt fails; the one after the overflow works.
    let long = "second ".repeat(300);
    assert_eq!(rig.run(&long).await, Outcome::Done);
    let sent = (0..provider.count()).map(|index| texts(&provider.request(index).messages));
    let sent: Vec<_> = sent.filter(|sent| sent.contains("SUMMARY")).collect();
    assert!(sent[0].contains(&long), "{sent:?}");
}

#[tokio::test]
async fn a_measurement_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let sizes = Arc::new(Sizes::default());
    let config = Config::new(router(""), vec![scripted(vec![])]);
    let log = SessionLog::create(&path).unwrap();
    let mut agent = Agent::with_session(config, log, mpsc::channel(1000).0).unwrap();
    agent.run(Some("go".into()), Default::default()).await;
    drop(agent);
    let mut config = Config::new(router(""), vec![scripted(vec![])]);
    config.compactor = Some(sizes.clone());
    let log = SessionLog::open(&path).unwrap();
    let mut agent = Agent::with_session(config, log, mpsc::channel(1000).0).unwrap();
    agent.run(Some("more".into()), Default::default()).await;
    assert_eq!(sizes.0.lock().unwrap()[0], (Moment::BeforePrompt, 1010));
}

fn reader() -> Arc<Fake> {
    Arc::new(fake("long", |_, _| async {
        Ok(ToolOutput::text("data ".repeat(4000)))
    }))
}

#[tokio::test]
async fn a_result_the_model_has_not_seen_is_not_summarised() {
    let steps = vec![
        Step::Calls(vec![("long", n(1))]),
        Step::Say("SUMMARY"),
        Step::Say("b"),
    ];
    let (mut rig, provider) = working(steps, |config| config.tools.push(reader()));
    rig.run(&"go ".repeat(500)).await;
    let sent = texts(&provider.request(2).messages);
    assert!(
        sent.contains("SUMMARY") && sent.contains(&"data ".repeat(4000)),
        "{sent}"
    );
    assert_valid(&provider.request(2).messages);
}

#[tokio::test]
async fn a_result_that_cannot_fit_is_summarised_and_the_model_told() {
    let steps = vec![
        Step::Calls(vec![("long", n(1))]),
        Step::Cut("no"), // the first attempt at a summary
        // By now it is too long to send at all.
        Step::Say("SUMMARY"),
        Step::Say("b"),
    ];
    let (mut rig, provider) = working(steps, |config| config.tools.push(reader()));
    assert_eq!(rig.run(&"go ".repeat(500)).await, Outcome::Done);
    let sent = texts(&provider.request(3).messages);
    assert!(
        sent.contains("SUMMARY") && !sent.contains("data data"),
        "{sent}"
    );
    assert!(sent.contains("latest tool results were too long"), "{sent}");
}
