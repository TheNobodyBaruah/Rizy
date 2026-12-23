//! Steering, follow-ups, hooks and the settled signal (FR-1.4, FR-1.5, FR-1.7).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{BoxFuture, Message, ProviderError};
use harness_core::{
    Compactor, ContextView, Delivery, EventKind, Hooks, Moment, Outcome, QueueMode, RunOptions,
    TurnDecision, TurnReport,
};
use harness_ext::ToolOutput;
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

#[tokio::test(start_paused = true)]
async fn steering_waits_for_the_whole_batch() {
    let log = Log::default();
    let calls = vec![("sleep", n(50)), ("sleep", n(100))];
    let mut rig = rig(vec![Step::Calls(calls)], vec![sleeper("sleep", &log)]);
    let handle = rig.handle.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(70)).await;
        assert_eq!(handle.steer("look here"), Delivery::ThisRun);
    });
    rig.run("go").await;
    assert_eq!(
        &rig.transcript()[4..],
        [
            "result: 50",
            "result: 100",
            "user: look here",
            "model: done"
        ]
    );
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn follow_ups_wait_until_idle_and_come_one_at_a_time() {
    for (mode, requests) in [(QueueMode::OneAtATime, 4), (QueueMode::All, 3)] {
        let steps = vec![
            Step::Calls(vec![("echo", n(1))]),
            Step::Say("a"),
            Step::Say("b"),
        ];
        let mut rig = rig_with(steps, vec![echo()], "", |config| config.queue_mode = mode);
        assert_eq!(rig.handle.follow_up("first"), Delivery::NextRun);
        rig.handle.follow_up("second");
        assert_eq!(rig.run("go").await, Outcome::Done);
        assert_eq!(rig.provider.count(), requests, "{mode:?}");
        let transcript = rig.transcript();
        let at = |line: &str| transcript.iter().position(|l| l == line).unwrap();
        assert!(at("model: a") < at("user: first") && at("user: first") < at("user: second"));
        assert_settled_once(&rig.drain());
    }
}

#[tokio::test]
async fn steering_comes_one_at_a_time_too() {
    let calls = || Step::Calls(vec![("echo", n(1))]);
    let mut rig = rig(vec![calls(), calls()], vec![echo()]);
    rig.handle.steer("one");
    rig.handle.steer("two");
    rig.run("go").await;
    let count = |index: usize, text: &str| {
        let sent = transcript(&rig.provider.request(index).messages);
        sent.iter().filter(|line| line.contains(text)).count()
    };
    assert_eq!(
        (count(0, "one"), count(0, "two"), count(1, "two")),
        (1, 0, 1)
    );
}

#[tokio::test]
async fn a_run_that_ends_early_keeps_what_is_queued() {
    let denied = Step::Fail(ProviderError::Unauthorized("no".into()));
    let mut rig = rig(vec![denied], vec![]);
    rig.handle.follow_up("later");
    assert!(matches!(rig.run("go").await, Outcome::Failed { .. }));
    assert!(!rig.transcript().contains(&"user: later".to_string()));
    let report = rig.agent.run(None, RunOptions::default()).await;
    assert_eq!(report.outcome, Outcome::Done);
    assert!(rig.transcript().contains(&"user: later".to_string()));
}

#[tokio::test]
async fn running_with_nothing_to_do_settles_without_a_request() {
    let mut rig = rig(vec![], vec![]);
    let report = rig.agent.run(None, RunOptions::default()).await;
    assert_eq!((report.outcome, rig.provider.count()), (Outcome::Done, 0));
    assert_settled_once(&rig.drain());
}

/// Answers from a list and remembers what it was told.
#[derive(Default)]
struct Host {
    decisions: Mutex<Vec<TurnDecision>>,
    errors: Mutex<Vec<bool>>,
}

impl Hooks for Host {
    fn on_turn_end<'a>(&'a self, report: &'a TurnReport<'a>) -> BoxFuture<'a, TurnDecision> {
        self.errors.lock().unwrap().push(report.error.is_some());
        let decision = self.decisions.lock().unwrap().pop();
        Box::pin(async move { decision.unwrap_or(TurnDecision::Neutral) })
    }
}

fn host(decision: TurnDecision) -> Arc<Host> {
    Arc::new(Host {
        decisions: Mutex::new(vec![decision]),
        ..Host::default()
    })
}

#[tokio::test]
async fn the_host_can_stop_or_extend_a_run() {
    let hooks = host(TurnDecision::Stop);
    let steps = vec![Step::Calls(vec![("echo", n(1))])];
    let mut stopped = rig_with(steps, vec![echo()], "", |c| c.hooks = hooks.clone());
    stopped.handle.follow_up("later");
    assert_eq!(stopped.run("go").await, Outcome::Stopped);
    assert_eq!(stopped.provider.count(), 1);
    assert_valid(stopped.agent.history());

    let hooks = host(TurnDecision::Continue("check your work".into()));
    let mut forced = rig_with(vec![Step::Say("a")], vec![], "", |c| {
        c.hooks = hooks.clone()
    });
    forced.handle.follow_up("later");
    assert_eq!(forced.run("go").await, Outcome::Done);
    assert_eq!(
        forced.transcript(),
        [
            "user: go",
            "model: a",
            "user: check your work",
            "model: done",
            "user: later",
            "model: done"
        ]
    );
}

#[tokio::test]
async fn after_an_error_the_host_is_told_but_not_obeyed() {
    let hooks = host(TurnDecision::Continue("again".into()));
    let mut rig = rig_with(vec![Step::Cut("half")], vec![], "", |c| {
        c.hooks = hooks.clone()
    });
    assert!(matches!(rig.run("go").await, Outcome::Failed { .. }));
    assert_eq!(*hooks.errors.lock().unwrap(), [true]);
    assert_eq!(rig.transcript(), ["user: go", "model: half"]);
}

#[tokio::test]
async fn forced_turns_count_towards_the_cap() {
    struct Forever;
    impl Hooks for Forever {
        fn on_turn_end<'a>(&'a self, _: &'a TurnReport<'a>) -> BoxFuture<'a, TurnDecision> {
            Box::pin(async { TurnDecision::Continue("more".into()) })
        }
    }
    let mut rig = rig_with(vec![], vec![], "", |config| {
        config.hooks = Arc::new(Forever);
        config.limits.max_turns = 3;
    });
    assert_eq!(rig.run("go").await, Outcome::TurnLimit);
    assert_eq!(rig.provider.count(), 3);
}

#[tokio::test]
async fn tools_finish_the_job_only_when_all_agree() {
    let finish = |name, error: bool| {
        fake(name, move |_, _| async move {
            Ok(ToolOutput {
                is_error: error,
                ..ToolOutput::text("ok").finishing()
            })
        })
    };
    for (calls, steer, requests) in [
        (vec!["finish", "finish"], false, 1),
        (vec!["finish", "echo"], false, 2),
        (vec!["finish", "failed"], false, 2),
        // The user spoke, so there is more to do.
        (vec!["finish"], true, 2),
    ] {
        let steps = vec![Step::Calls(
            calls.iter().map(|name| (*name, n(1))).collect(),
        )];
        let tools = vec![finish("finish", false), finish("failed", true), echo()];
        let mut rig = rig_with(steps, tools, "", |c| {
            if steer {
                c.hooks = Arc::new(Host::default());
            }
        });
        if steer {
            // The first goes with the prompt, the second is waiting when the tools finish.
            rig.handle.steer("a");
            rig.handle.steer("b");
        }
        assert_eq!(rig.run("go").await, Outcome::Done);
        assert_eq!(rig.provider.count(), requests, "{calls:?}");
        assert_valid(rig.agent.history());
    }
}

/// Replaces the conversation with a summary at one moment.
struct Summary {
    at: Moment,
    log: Log,
}

impl Compactor for Summary {
    fn compact<'a>(
        &'a self,
        moment: Moment,
        view: &'a ContextView<'a>,
    ) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async move {
            if moment != self.at || view.messages.len() < 2 && moment != Moment::Overflow {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
            self.log.add("compacted");
            Ok(Some(vec![Message::user(vec![text("summary")])]))
        })
    }
}

#[tokio::test(start_paused = true)]
async fn settled_waits_for_compaction_and_history_stays_whole() {
    let log = Log::default();
    let compactor = Summary {
        at: Moment::AfterTurn,
        log: log.clone(),
    };
    let mut rig = rig_with(vec![Step::Say("a")], vec![], "", |c| {
        c.compactor = Some(Arc::new(compactor))
    });
    rig.run("go").await;
    assert_eq!(log.entries(), ["compacted"]);
    let events = rig.drain();
    assert_settled_once(&events);
    let compacted = events
        .iter()
        .position(|e| matches!(e.kind, EventKind::Compacted { .. }));
    assert!(compacted.is_some());
    assert_eq!(
        rig.transcript(),
        ["user: go", "model: a"],
        "the stored history is untouched"
    );
    rig.run("next").await;
    assert_eq!(
        transcript(&rig.provider.request(1).messages),
        ["user: summary", "user: next"]
    );
}

#[tokio::test(start_paused = true)]
async fn an_overflow_compacts_once_and_retries_once() {
    let overflow = || Step::Fail(ProviderError::ContextOverflow("long".into()));
    for (steps, outcome) in [
        (vec![overflow()], Outcome::Done),
        (vec![overflow(), overflow()], Outcome::ContextOverflow),
    ] {
        let compactor = Summary {
            at: Moment::Overflow,
            log: Log::default(),
        };
        let mut rig = rig_with(steps, vec![], "", |c| {
            c.compactor = Some(Arc::new(compactor))
        });
        assert_eq!(rig.run("go").await, outcome);
        assert_eq!(rig.provider.count(), 2);
    }
}

#[tokio::test(start_paused = true)]
async fn outgrowing_the_model_compacts_before_giving_up() {
    // Too long for every configured model, so no provider gets to say so.
    let long = "x".repeat(400_000);
    let compactor = Summary {
        at: Moment::Overflow,
        log: Log::default(),
    };
    let mut rig = rig_with(vec![], vec![], "", |c| {
        c.compactor = Some(Arc::new(compactor))
    });
    assert_eq!(rig.run(&long).await, Outcome::Done);
    assert_eq!(
        transcript(&rig.provider.request(0).messages),
        ["user: summary"]
    );

    let mut rig = common::rig(vec![], vec![]);
    let Outcome::Refused(refusal) = rig.run(&long).await else {
        panic!()
    };
    assert!(refusal.to_string().contains("context"), "{refusal}");
}

#[tokio::test(start_paused = true)]
async fn a_summary_is_not_mistaken_for_an_unanswered_prompt() {
    let compactor = Summary {
        at: Moment::AfterTurn,
        log: Log::default(),
    };
    let mut rig = rig_with(vec![], vec![], "", |c| {
        c.compactor = Some(Arc::new(compactor))
    });
    rig.run("go").await;
    let report = rig.agent.run(None, RunOptions::default()).await;
    assert_eq!((report.outcome, rig.provider.count()), (Outcome::Done, 1));
}
