//! Cancellation (FR-1.6), including at twelve points of a turn.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{BoxFuture, Content, Event, Message, ProviderError};
use harness_core::{
    Agent, AgentEvent, CancellationToken, Compactor, Config, ContextView, EventKind, Hooks,
    Identity, Moment, Outcome, RunOptions, TurnDecision, TurnReport,
};
use harness_ext::ToolOutput;
use std::{fs, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{sync::mpsc, time::Instant};

/// Runs `rig` and cancels it when an event matches.
async fn cancel_when(rig: &mut Rig, when: impl Fn(&EventKind) -> bool + Send + 'static) -> Outcome {
    let cancel = CancellationToken::new();
    let (forward, kept) = mpsc::channel(10_000);
    let mut events = std::mem::replace(&mut rig.events, kept);
    let trigger = cancel.clone();
    let watch = async {
        while let Some(event) = events.recv().await {
            if when(&event.kind) {
                trigger.cancel();
            }
            let settled = matches!(event.kind, EventKind::Settled { .. });
            forward.send(event).await.unwrap();
            if settled {
                break;
            }
        }
        while let Ok(event) = events.try_recv() {
            forward.send(event).await.unwrap();
        }
    };
    let options = RunOptions {
        cancel,
        ..RunOptions::default()
    };
    let (report, ()) = tokio::join!(rig.agent.run(Some("go".into()), options), watch);
    let seen = rig.drain();
    assert_settled_once(&seen);
    // Later events go straight to the test again.
    rig.events = events;
    report.outcome
}

/// Never returns by itself.
struct Stuck(CancellationToken);

impl Hooks for Stuck {
    fn on_turn_end<'a>(&'a self, report: &'a TurnReport<'a>) -> BoxFuture<'a, TurnDecision> {
        Box::pin(async {
            if report.turn == 1 && !self.0.is_cancelled() {
                self.0.cancel();
                std::future::pending::<()>().await;
            }
            TurnDecision::Neutral
        })
    }
}

impl Compactor for Stuck {
    fn compact<'a>(
        &'a self,
        _: Moment,
        _: &'a ContextView<'a>,
    ) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async {
            if !self.0.is_cancelled() {
                self.0.cancel();
                std::future::pending::<()>().await;
            }
            Ok(None)
        })
    }
}

type Watch = Box<dyn Fn(&EventKind) -> bool + Send>;

#[tokio::test(start_paused = true)]
async fn a_run_cancelled_at_any_of_twelve_points_can_go_on() {
    let calls = |name| Step::Calls(vec![(name, n(1)), (name, n(2))]);
    let busy = || {
        let hour = Some(Duration::from_secs(60));
        Step::Fail(ProviderError::RateLimited {
            status: 429,
            message: String::new(),
            retry_after: hour,
        })
    };
    fn on(watch: impl Fn(&EventKind) -> bool + Send + 'static) -> Watch {
        Box::new(watch)
    }
    fn message(kind: &EventKind, wanted: fn(&Content) -> bool) -> bool {
        matches!(kind, EventKind::Message(m) if m.content.iter().any(wanted))
    }
    let points: Vec<(&str, Step, Watch)> = vec![
        (
            "as the run starts",
            Step::Hold(Part::Nothing),
            on(|k| matches!(k, EventKind::Message(_))),
        ),
        (
            "when the model is chosen",
            Step::Hold(Part::Nothing),
            on(|k| matches!(k, EventKind::ModelResolved(_))),
        ),
        (
            "while waiting",
            Step::Hold(Part::Nothing),
            on(|k| matches!(k, EventKind::Requested { .. })),
        ),
        (
            "mid-reasoning",
            Step::Hold(Part::Reasoning),
            on(|k| matches!(k, EventKind::Model(Event::Reasoning { .. }))),
        ),
        (
            "mid-text",
            Step::Hold(Part::Text),
            on(|k| matches!(k, EventKind::Model(Event::Text { .. }))),
        ),
        (
            "mid-arguments",
            Step::Hold(Part::Arguments),
            on(|k| matches!(k, EventKind::Model(Event::ToolCallArguments { .. }))),
        ),
        (
            "before the tools start",
            calls("forever"),
            on(|k| message(k, |c| matches!(c, Content::ToolCall { .. }))),
        ),
        (
            "mid-batch",
            calls("forever"),
            on(|k| matches!(k, EventKind::ToolStarted { .. })),
        ),
        (
            "in a tool that runs alone",
            calls("alone"),
            on(|k| matches!(k, EventKind::ToolStarted { .. })),
        ),
        (
            "in a tool that does not listen",
            calls("deaf"),
            on(|k| matches!(k, EventKind::ToolStarted { .. })),
        ),
        (
            "after the batch",
            calls("echo"),
            on(|k| message(k, |c| matches!(c, Content::ToolResult { .. }))),
        ),
        (
            "while waiting to retry",
            busy(),
            on(|k| matches!(k, EventKind::Retrying { .. })),
        ),
    ];
    assert_eq!(points.len(), 12);
    for (point, step, when) in points {
        let forever = |name| {
            fake(name, |_, context| async move {
                context.cancelled().await;
                Ok(ToolOutput::error("stopped"))
            })
        };
        let alone = Fake {
            exclusive: true,
            ..forever("alone")
        };
        let deaf = fake("deaf", |_, _| std::future::pending());
        let mut steps = vec![step];
        if point == "after the batch" {
            // The next request may go out before the cancellation arrives, but cannot finish.
            steps.push(Step::Hold(Part::Nothing));
        }
        let mut rig = rig(steps, vec![echo(), forever("forever"), alone, deaf]);
        rig.handle.follow_up("later");
        let start = Instant::now();
        assert_eq!(
            cancel_when(&mut rig, when).await,
            Outcome::Cancelled,
            "{point}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "{point}: {:?}",
            start.elapsed()
        );
        assert_valid(rig.agent.history());
        assert!(
            !rig.transcript().contains(&"user: later".into()),
            "{point}: queue lost"
        );

        let options = RunOptions::default();
        let report = rig.agent.run(Some("go on".into()), options).await;
        assert_eq!(report.outcome, Outcome::Done, "{point}");
        assert_valid(rig.agent.history());
        assert!(
            rig.transcript().contains(&"user: later".into()),
            "{point}: queue lost"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn hooks_and_compaction_can_be_cancelled_too() {
    for compaction in [false, true] {
        let cancel = CancellationToken::new();
        let stuck = Arc::new(Stuck(cancel.clone()));
        let mut rig = rig_with(vec![Step::Say("a")], vec![], "", |config| {
            if compaction {
                config.compactor = Some(stuck.clone());
            } else {
                config.hooks = stuck.clone();
            }
        });
        let options = RunOptions {
            cancel,
            ..RunOptions::default()
        };
        let report = rig.agent.run(Some("go".into()), options).await;
        assert_eq!(report.outcome, Outcome::Cancelled);
        assert_settled_once(&rig.drain());
        assert_eq!(rig.run("go on").await, Outcome::Done);
        assert_valid(rig.agent.history());
    }
}

#[tokio::test(start_paused = true)]
async fn text_received_before_the_cancellation_is_kept() {
    let mut rig = rig(vec![Step::Hold(Part::Text)], vec![]);
    let text = |k: &EventKind| matches!(k, EventKind::Model(Event::Text { .. }));
    cancel_when(&mut rig, text).await;
    assert_eq!(rig.transcript(), ["user: go", "model: partial"]);
}

#[tokio::test(start_paused = true)]
async fn finished_calls_keep_their_results() {
    let log = Log::default();
    let calls = vec![("sleep", n(1)), ("sleep", n(1_000_000))];
    let mut rig = rig(vec![Step::Calls(calls)], vec![sleeper("sleep", &log)]);
    let first_done = |k: &EventKind| matches!(k, EventKind::ToolFinished { .. });
    assert_eq!(cancel_when(&mut rig, first_done).await, Outcome::Cancelled);
    let transcript = rig.transcript();
    assert_eq!(transcript[4], "result: 1");
    assert!(transcript[5].starts_with("error: ") && transcript[5].contains("cancelled"));
}

#[tokio::test(start_paused = true)]
async fn a_full_channel_does_not_block_a_cancellation() {
    let provider = scripted(vec![]);
    let config = Config::new(router(""), vec![provider]);
    let (send, events) = mpsc::channel(1);
    let mut agent = Agent::new(config, send).unwrap();
    let cancel = CancellationToken::new();
    let options = RunOptions {
        cancel: cancel.clone(),
        ..RunOptions::default()
    };
    let run = tokio::spawn(async move { agent.run(Some("go".into()), options).await.outcome });
    tokio::time::sleep(Duration::from_secs(1)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(60), run).await;
    assert_eq!(
        outcome.expect("the run is stuck").unwrap(),
        Outcome::Cancelled
    );
    drop(events);
}

/// Runs a child agent, as subagents will.
fn delegate(send: mpsc::Sender<AgentEvent>, depth: u32, log: Log) -> Fake {
    fake("delegate", move |_, context| {
        let (send, log) = (send.clone(), log.clone());
        async move {
            let deeper = delegate(send.clone(), depth + 1, log.clone());
            let step = if depth < 3 {
                Step::Calls(vec![("delegate", n(1))])
            } else {
                Step::Hold(Part::Text)
            };
            let mut config = Config::new(router(""), vec![scripted(vec![step])]);
            config.identity = Identity::child(depth);
            config.tools = vec![Arc::new(deeper)];
            let mut agent = Agent::new(config, send).unwrap();
            let options = RunOptions {
                cancel: context.token(),
                ..RunOptions::default()
            };
            let report = agent.run(Some("sub".into()), options).await;
            log.add(format!("{depth}: {:?}", report.outcome));
            Ok(ToolOutput::text("child ended"))
        }
    })
}

#[tokio::test(start_paused = true)]
async fn cancelling_takes_down_the_whole_tree() {
    let provider = scripted(vec![Step::Calls(vec![("delegate", n(1))])]);
    let (send, mut events) = mpsc::channel(10_000);
    let log = Log::default();
    let mut config = Config::new(router(""), vec![provider]);
    config.tools = vec![Arc::new(delegate(send.clone(), 1, log.clone()))];
    let mut agent = Agent::new(config, send).unwrap();
    let cancel = CancellationToken::new();
    let options = RunOptions {
        cancel: cancel.clone(),
        ..RunOptions::default()
    };
    let run = tokio::spawn(async move { agent.run(Some("go".into()), options).await.outcome });
    let mut settled = Vec::new();
    while let Some(event) = events.recv().await {
        if event.depth == 3 && matches!(event.kind, EventKind::Model(_)) {
            cancel.cancel();
        }
        if matches!(event.kind, EventKind::Settled { .. }) {
            settled.push(event.depth);
            if event.depth == 0 {
                break;
            }
        }
    }
    assert_eq!(run.await.unwrap(), Outcome::Cancelled);
    assert_eq!(
        log.entries(),
        ["3: Cancelled", "2: Cancelled", "1: Cancelled"]
    );
    assert_eq!(settled, [3, 2, 1, 0]);
}

fn alive(pid: &str) -> bool {
    PathBuf::from("/proc").join(pid.trim()).exists()
}

/// Real processes and files, so real time.
#[tokio::test]
async fn cancelling_leaves_no_process_and_no_half_written_file() {
    let dir = tempfile::tempdir().unwrap();
    let (target, pid) = (dir.path().join("out.txt"), dir.path().join("pid"));
    let paths = (target.clone(), pid.clone());
    let writer = fake("write", move |_, context| {
        let (target, pid) = paths.clone();
        async move {
            let partial = target.with_extension("partial");
            fs::write(&partial, "half").unwrap();
            let mut child = tokio::process::Command::new("sleep")
                .arg("600")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            fs::write(pid, child.id().unwrap().to_string()).unwrap();
            context.report("started").await;
            tokio::select! {
                _ = child.wait() => {
                    fs::rename(&partial, &target).unwrap();
                    Ok(ToolOutput::text("written"))
                }
                () = context.cancelled() => {
                    child.kill().await.unwrap();
                    fs::remove_file(&partial).unwrap();
                    Ok(ToolOutput::error("cancelled"))
                }
            }
        }
    });
    let mut rig = rig(vec![Step::Calls(vec![("write", n(1))])], vec![writer]);
    let started = |k: &EventKind| matches!(k, EventKind::ToolProgress { .. });
    assert_eq!(cancel_when(&mut rig, started).await, Outcome::Cancelled);
    assert!(
        !alive(&fs::read_to_string(&pid).unwrap()),
        "the process is still running"
    );
    let left: Vec<_> = fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["pid"]);
    assert_valid(rig.agent.history());
}

/// Several threads and calls, so that a report is always waiting when the loop looks.
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn a_tool_that_never_stops_talking_can_be_cancelled() {
    let chatty = fake("chatty", |_, context| async move {
        loop {
            context.report("still here").await;
        }
    });
    let mut config = Config::new(
        router(""),
        vec![scripted(vec![Step::Calls(vec![("chatty", n(1)); 16])])],
    );
    config.tools = vec![Arc::new(chatty)];
    config.limits.grace = Duration::from_millis(100);
    let (send, mut events) = mpsc::channel(1000);
    let mut agent = Agent::new(config, send).unwrap();
    let cancel = CancellationToken::new();
    let options = RunOptions {
        cancel: cancel.clone(),
        ..RunOptions::default()
    };
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let run = tokio::spawn(async move { agent.run(Some("go".into()), options).await.outcome });
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(5), run).await;
    assert_eq!(
        outcome.expect("the run cannot be stopped").unwrap(),
        Outcome::Cancelled
    );
}
