//! Saving, resuming and repairing conversations (FR-4.1, FR-4.2).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{Content, Event, Message, ProviderError, Role};
use harness_core::{
    Agent, Compactor, Config, ContextView, EventKind, Identity, Moment, Outcome, RunOptions,
    SessionLog, route::DataClass,
};
use harness_ext::Tool;
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::sync::mpsc;

fn scratch() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    (dir, path)
}

/// An agent on the session at `path`, which is created if necessary.
fn open(path: &Path, steps: Vec<Step>, change: impl FnOnce(&mut Config)) -> Rig {
    let log = if path.exists() {
        SessionLog::open(path)
    } else {
        SessionLog::create(path)
    };
    let provider = scripted(steps);
    let mut config = Config::new(router(""), vec![provider.clone()]);
    config.tools = vec![Arc::new(echo())];
    change(&mut config);
    let (send, events) = mpsc::channel(10_000);
    let agent = Agent::with_session(config, log.unwrap(), send).unwrap();
    Rig {
        handle: agent.handle(),
        agent,
        events,
        provider,
    }
}

fn plain(path: &Path, steps: Vec<Step>) -> Rig {
    open(path, steps, |_| {})
}

fn calls() -> Step {
    Step::Calls(vec![("echo", n(1)), ("echo", n(2))])
}

#[tokio::test]
async fn a_conversation_goes_on_where_it_stopped() {
    let (_dir, path) = scratch();
    let mut first = plain(&path, vec![calls(), Step::Say("three")]);
    first.run("go").await;
    let (history, sent) = (first.agent.history().to_vec(), first.provider.request(1));
    drop(first);
    let mut second = plain(&path, vec![]);
    assert_eq!(second.agent.history(), history);
    second.run("more").await;
    let resumed = second.provider.request(0);
    assert!(
        resumed.messages.starts_with(&sent.messages),
        "signed reasoning must stay valid"
    );
    assert_eq!(resumed.messages.len(), history.len() + 1);
}

#[tokio::test]
async fn results_that_finish_out_of_order_are_saved_and_read_in_order() {
    let (_dir, path) = scratch();
    let log = Log::default();
    let sleep = || -> Vec<Arc<dyn Tool>> { vec![Arc::new(sleeper("sleep", &log))] };
    let steps = vec![Step::Calls(vec![("sleep", n(30)), ("sleep", n(1))])];
    let mut rig = open(&path, steps, |config| config.tools = sleep());
    rig.run("go").await;
    let history = rig.agent.history().to_vec();
    drop(rig);
    assert_eq!(
        open(&path, vec![], |config| config.tools = sleep())
            .agent
            .history(),
        history
    );
}

#[tokio::test]
async fn the_sessions_model_survives_a_restart() {
    let (_dir, path) = scratch();
    let rig = plain(&path, vec![]);
    rig.handle
        .set_session_pin(Some("acme/small".parse().unwrap()))
        .unwrap();
    drop(rig);
    let mut rig = plain(&path, vec![]);
    rig.run("go").await;
    assert_eq!(rig.provider.request(0).model.to_string(), "acme/small");
    rig.handle.set_session_pin(None).unwrap();
    drop(rig);
    let mut rig = plain(&path, vec![]);
    rig.run("go").await;
    assert_eq!(rig.provider.request(0).model.to_string(), "acme/large");
}

#[tokio::test]
async fn a_data_class_can_be_raised_but_only_lowered_on_purpose() {
    let (_dir, path) = scratch();
    let class = |class| move |config: &mut Config| config.data_class = class;
    let seen = |rig: &mut Rig| {
        let events = rig.drain();
        events.iter().find_map(|e| match &e.kind {
            EventKind::ModelResolved(decision) => Some(decision.data_class),
            _ => None,
        })
    };
    open(&path, vec![], class(Some(DataClass::Proprietary)));
    for config in [None, Some(DataClass::Public)] {
        let mut rig = open(&path, vec![], class(config));
        rig.run("go").await;
        assert_eq!(seen(&mut rig), Some(Some(DataClass::Proprietary)));
    }
    let mut log = SessionLog::open(&path).unwrap();
    log.reclassify(Some(DataClass::Internal), "published in the meantime")
        .unwrap();
    drop(log);
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains("published in the meantime")
    );
    let mut rig = open(&path, vec![], class(None));
    rig.run("go").await;
    assert_eq!(seen(&mut rig), Some(Some(DataClass::Internal)));
}

fn has_reasoning(messages: &[Message]) -> bool {
    messages
        .iter()
        .flat_map(|m| &m.content)
        .any(|c| matches!(c, Content::Reasoning { .. }))
}

#[tokio::test]
async fn signed_reasoning_is_left_out_once_the_instructions_changed() {
    let (_dir, path) = scratch();
    plain(&path, vec![calls()]).run("go").await;
    for _ in 0..2 {
        // The second time, the instructions are the same as the time before.
        let mut rig = open(&path, vec![], |config| {
            config.system = Some("Be brief.".into())
        });
        rig.run("more").await;
        assert!(!has_reasoning(&rig.provider.request(0).messages));
        assert!(has_reasoning(rig.agent.history()), "the record keeps it");
    }
}

#[tokio::test]
async fn an_earlier_point_can_be_continued_separately() {
    let (_dir, path) = scratch();
    let mut rig = plain(&path, vec![Step::Say("a"), Step::Say("b")]);
    rig.run("one").await;
    rig.run("two").await;
    drop(rig);
    let points = SessionLog::open(&path).unwrap().points();
    let after_a = points[1].0;
    let log = SessionLog::open_at(&path, after_a).unwrap();
    let provider = scripted(vec![Step::Say("c")]);
    let config = Config::new(router(""), vec![provider]);
    let mut agent = Agent::with_session(config, log, mpsc::channel(1000).0).unwrap();
    agent.run(Some("three".into()), RunOptions::default()).await;
    let expected = ["user: one", "model: a", "user: three", "model: c"];
    assert_eq!(transcript(agent.history()), expected);
    drop(agent);
    // The latest work is what opens next; the other branch is still there.
    assert_eq!(plain(&path, vec![]).transcript(), expected);
    let old = SessionLog::open_at(&path, points[3].0).unwrap();
    let texts: Vec<_> = old
        .points()
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    assert_eq!(
        transcript(&texts),
        ["user: one", "model: a", "user: two", "model: b"]
    );
}

/// Not a test of its own: `nothing_runs_that_could_not_be_saved` limits how large its files get.
#[tokio::test]
#[ignore = "started by another test"]
async fn starved() {
    let Ok(path) = std::env::var("RIZY_SESSION") else {
        return;
    };
    let ran = Log::default();
    let mut rig = open(
        Path::new(&path),
        vec![Step::Calls(vec![("sleep", n(1))])],
        |config| {
            config.tools = vec![Arc::new(sleeper("sleep", &ran))];
        },
    );
    let long = "x".repeat(100_000);
    let Outcome::Failed { reason } = rig.run(&long).await else {
        panic!()
    };
    assert!(reason.contains("could not be saved"), "{reason}");
    assert_eq!(rig.provider.count(), 0);
    assert!(ran.entries().is_empty() && rig.agent.history().is_empty());
    assert_settled_once(&rig.drain());
    // Even something short is refused now, since the end of the file is unknown.
    assert!(matches!(rig.run("go").await, Outcome::Failed { .. }));
    assert_eq!(rig.provider.count(), 0);
}

/// As above, but the file is full only once a tool has finished.
#[tokio::test]
#[ignore = "started by another test"]
async fn starved_later() {
    let Ok(path) = std::env::var("RIZY_SESSION") else {
        return;
    };
    let big = fake("big", |_, _| async {
        Ok(harness_ext::ToolOutput::text("x".repeat(100_000)))
    });
    let stuck = fake("stuck", |_, context| async move {
        context.cancelled().await;
        Ok(harness_ext::ToolOutput::text("stopped"))
    });
    let steps = vec![Step::Calls(vec![("big", n(1)), ("stuck", n(2))])];
    let mut rig = open(Path::new(&path), steps, |config| {
        config.tools = vec![Arc::new(big), Arc::new(stuck)];
    });
    let run = tokio::time::timeout(Duration::from_secs(5), rig.run("go"));
    let Outcome::Failed { reason } = run.await.expect("the other tool was not stopped") else {
        panic!()
    };
    assert!(reason.contains("could not be saved"), "{reason}");
    assert_eq!(rig.provider.count(), 1);
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn nothing_runs_that_could_not_be_saved() {
    for test in ["starved", "starved_later"] {
        let (_dir, path) = scratch();
        let limited = "trap '' XFSZ; ulimit -f 50; exec \"$0\" \"$1\" --exact --ignored";
        let output = Command::new("bash")
            .args(["-c", limited])
            .arg(std::env::current_exe().unwrap())
            .arg(test)
            .env("RIZY_SESSION", &path)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}"
        );
        check_recovery(&path, test).await;
    }
}

fn result(id: &str, output: &str) -> Content {
    Content::ToolResult {
        call_id: id.into(),
        output: output.into(),
        is_error: false,
    }
}

fn asks(ids: &[&str]) -> Message {
    let call = |id: &&str| Content::ToolCall {
        id: (*id).into(),
        name: "echo".into(),
        arguments: n(1),
    };
    Message {
        role: Role::Assistant,
        model: None,
        content: ids.iter().map(call).collect(),
    }
}

#[test]
fn missing_duplicate_misplaced_and_orphaned_results_are_repaired() {
    let user = |content: Vec<Content>| Message::user(content);
    for (broken, expected) in [
        (vec![asks(&["a"])], vec!["call: echo", "error"]),
        (
            vec![asks(&["a"]), user(vec![result("a", "1"), result("a", "2")])],
            vec!["call: echo", "result: 1"],
        ),
        (
            vec![
                asks(&["a", "b"]),
                user(vec![result("b", "2")]),
                "hi".into(),
                user(vec![result("a", "1")]),
            ],
            vec![
                "call: echo",
                "call: echo",
                "result: 1",
                "result: 2",
                "user: hi",
            ],
        ),
        (
            vec!["hi".into(), user(vec![result("x", "1")])],
            vec!["user: hi"],
        ),
        (
            vec![
                asks(&["a", "a"]),
                "hi".into(),
                user(vec![result("a", "1"), result("a", "2")]),
            ],
            vec![
                "call: echo",
                "call: echo",
                "result: 1",
                "result: 2",
                "user: hi",
            ],
        ),
        // Some providers number the calls of every answer from zero.
        (
            vec![asks(&["a"]), asks(&["a"]), user(vec![result("a", "2")])],
            vec!["call: echo", "error", "call: echo", "result: 2"],
        ),
    ] {
        let (_dir, path) = scratch();
        let mut log = SessionLog::create(&path).unwrap();
        for message in &broken {
            log.import(message.clone()).unwrap();
        }
        drop(log);
        let before = fs::read(&path).unwrap();
        let history = |log: &SessionLog| -> Vec<Message> {
            log.points()
                .into_iter()
                .map(|(_, message)| message)
                .collect()
        };
        let repaired = history(&SessionLog::open(&path).unwrap());
        assert_valid(&repaired);
        let lines = transcript(&repaired);
        assert_eq!(lines.len(), expected.len(), "{lines:?}");
        assert!(
            lines.iter().zip(&expected).all(|(l, e)| l.starts_with(e)),
            "{lines:?}"
        );
        let after = fs::read(&path).unwrap();
        assert!(after.starts_with(&before) && after.len() > before.len());
        assert_eq!(history(&SessionLog::open(&path).unwrap()), repaired);
        assert_eq!(
            fs::read(&path).unwrap(),
            after,
            "a second repair must do nothing"
        );
    }
}

/// Checks everything that must hold for a session whose process died.
async fn check_recovery(path: &Path, point: &str) {
    let before = fs::read(path).unwrap();
    let rig = plain(path, vec![]);
    let history = rig.agent.history().to_vec();
    assert_valid(&history);
    drop(rig);
    let repaired = fs::read(path).unwrap();
    assert!(
        repaired.starts_with(&before),
        "{point}: an original line changed"
    );
    drop(plain(path, vec![]));
    assert_eq!(
        fs::read(path).unwrap(),
        repaired,
        "{point}: a second repair did something"
    );
    let mut rig = plain(path, vec![]);
    assert_eq!(rig.agent.history(), history, "{point}");
    assert_eq!(rig.run("go on").await, Outcome::Done, "{point}");
    assert_valid(rig.agent.history());
    assert_valid(&rig.provider.request(0).messages);
}

const POINTS: [&str; 12] = [
    "prompt saved",
    "request sent",
    "mid-text",
    "mid-arguments",
    "calls saved",
    "tool started",
    "inside a tool",
    "between two results",
    "batch saved",
    "waiting to retry",
    "inside compaction",
    "settled",
];

/// Ends this process at once, as a crash or `kill -9` would.
fn die() -> ! {
    let _ = Command::new("kill")
        .args(["-9", &std::process::id().to_string()])
        .status();
    loop {
        std::thread::park();
    }
}

struct Deadly;

impl Compactor for Deadly {
    fn compact<'a>(
        &'a self,
        moment: Moment,
        _: &'a ContextView<'a>,
    ) -> harness_ai::BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async move {
            if moment == Moment::AfterTurn {
                die()
            } else {
                Ok(None)
            }
        })
    }
}

/// Not a test of its own: `a_killed_process_can_go_on` runs it in a process that dies.
#[tokio::test]
#[ignore = "started by another test"]
async fn victim() {
    let Ok(point) = std::env::var("RIZY_KILL_AT") else {
        return;
    };
    let path = PathBuf::from(std::env::var("RIZY_SESSION").unwrap());
    let step = match &*point {
        "request sent" => Step::Hold(Part::Nothing),
        "mid-text" => Step::Hold(Part::Text),
        "mid-arguments" => Step::Hold(Part::Arguments),
        "waiting to retry" => Step::Fail(ProviderError::RateLimited {
            status: 429,
            message: String::new(),
            retry_after: Some(Duration::from_secs(60)),
        }),
        "inside a tool" => Step::Calls(vec![("echo", n(1)), ("deadly", n(2))]),
        "between two results" => Step::Calls(vec![("echo", n(1)), ("stuck", n(2))]),
        "inside compaction" | "settled" => Step::Say("a"),
        _ => calls(),
    };
    let deadly = fake("deadly", |_, _| async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        die()
    });
    let stuck = fake("stuck", |_, _| std::future::pending());
    let log = SessionLog::create(&path).unwrap();
    let mut config = Config::new(router(""), vec![scripted(vec![step])]);
    config.tools = vec![Arc::new(echo()), Arc::new(deadly), Arc::new(stuck)];
    if point == "inside compaction" {
        config.compactor = Some(Arc::new(Deadly));
    }
    let (send, mut events) = mpsc::channel(1);
    let mut agent = Agent::with_session(config, log, send).unwrap();
    let watch = async {
        while let Some(event) = events.recv().await {
            let holds = |wanted: fn(&Content) -> bool| matches!(&event.kind, EventKind::Message(m) if m.content.iter().any(wanted));
            let now = match &*point {
                "prompt saved" => holds(|c| matches!(c, Content::Text { .. })),
                "request sent" => matches!(event.kind, EventKind::Requested { .. }),
                "mid-text" => matches!(event.kind, EventKind::Model(Event::Text { .. })),
                "mid-arguments" => {
                    matches!(
                        event.kind,
                        EventKind::Model(Event::ToolCallArguments { .. })
                    )
                }
                "calls saved" => holds(|c| matches!(c, Content::ToolCall { .. })),
                "tool started" => matches!(event.kind, EventKind::ToolStarted { .. }),
                "between two results" => matches!(event.kind, EventKind::ToolFinished { .. }),
                "batch saved" => holds(|c| matches!(c, Content::ToolResult { .. })),
                "waiting to retry" => matches!(event.kind, EventKind::Retrying { .. }),
                "settled" => matches!(event.kind, EventKind::Settled { .. }),
                _ => false,
            };
            if now {
                die();
            }
        }
    };
    tokio::join!(agent.run(Some("go".into()), RunOptions::default()), watch);
}

#[tokio::test]
async fn a_killed_process_can_go_on() {
    for point in POINTS {
        let (_dir, path) = scratch();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["victim", "--exact", "--ignored"])
            .env("RIZY_KILL_AT", point)
            .env("RIZY_SESSION", &path)
            .output()
            .unwrap()
            .status;
        assert_eq!(
            status.signal(),
            Some(9),
            "{point}: the process was not killed"
        );
        let history = transcript(plain(&path, vec![]).agent.history());
        assert_eq!(history[0], "user: go", "{point}: the prompt was lost");
        let count = |start: &str| {
            history
                .iter()
                .filter(|line| line.starts_with(start))
                .count()
        };
        match point {
            "between two results" | "inside a tool" => {
                assert_eq!(count("result: 1"), 1, "{point}: a finished result was lost");
                assert!(
                    history.last().unwrap().contains("effects are unknown"),
                    "{history:?}"
                );
            }
            "calls saved" => assert_eq!(count("error"), 2, "{history:?}"),
            _ => {}
        }
        check_recovery(&path, point).await;
    }
}

#[tokio::test]
async fn a_session_cut_at_any_byte_can_go_on() {
    let (_dir, path) = scratch();
    let mut rig = plain(&path, vec![calls(), Step::Say("three")]);
    let header = fs::read(&path)
        .unwrap()
        .iter()
        .position(|b| *b == b'\n')
        .unwrap()
        + 1;
    rig.run("go").await;
    drop(rig);
    let whole = fs::read(&path).unwrap();
    // Include a repair, so that one can be interrupted as well.
    let results = String::from_utf8(whole.clone()).unwrap();
    let cut = results.rfind("\"kind\":\"result\"").unwrap();
    fs::write(&path, &whole[..cut]).unwrap();
    drop(SessionLog::open(&path).unwrap());
    let repaired = fs::read(&path).unwrap();
    assert!(repaired.len() > cut);
    for whole in [whole, repaired] {
        for length in header..=whole.len() {
            fs::write(&path, &whole[..length]).unwrap();
            if length % 97 == 0 {
                check_recovery(&path, &format!("cut at {length}")).await;
            } else {
                let points = SessionLog::open(&path).unwrap().points();
                let messages: Vec<_> = points.into_iter().map(|(_, message)| message).collect();
                assert_valid(&messages);
                assert!(fs::read(&path).unwrap().starts_with(&whole[..length]));
            }
        }
    }
}

#[tokio::test]
async fn a_child_without_a_session_is_not_mixed_into_its_parents() {
    let (_dir, path) = scratch();
    let mut child = rig_with(vec![Step::Say("child")], vec![], "", |config| {
        config.identity = Identity::child(1);
    });
    let mut parent = plain(&path, vec![Step::Say("parent")]);
    child.run("sub").await;
    parent.run("go").await;
    assert!(!fs::read_to_string(&path).unwrap().contains("sub"));
}

#[tokio::test]
async fn a_run_dropped_while_tools_work_is_picked_up_from_the_file() {
    let (_dir, path) = scratch();
    let stuck = fake("stuck", |_, _| std::future::pending());
    let steps = vec![Step::Calls(vec![("echo", n(1)), ("stuck", n(2))])];
    let mut rig = open(&path, steps, |config| config.tools.push(Arc::new(stuck)));
    let run = rig.run("go");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), run)
            .await
            .is_err()
    );
    assert_eq!(rig.run("more").await, Outcome::Done);
    let history = rig.transcript();
    assert!(history.contains(&"result: 1".into()), "{history:?}");
    assert!(
        history
            .iter()
            .any(|line| line.contains("effects are unknown")),
        "{history:?}"
    );
    assert_valid(&rig.provider.request(1).messages);
    let kept = rig.agent.history().to_vec();
    drop(rig);
    assert_eq!(plain(&path, vec![]).agent.history(), kept);
}

#[test]
fn a_repair_keeps_the_data_class_and_the_model() {
    let (_dir, path) = scratch();
    let mut log = SessionLog::create(&path).unwrap();
    log.import("hi".into()).unwrap();
    log.import(Message::user(vec![result("x", "1")])).unwrap();
    log.reclassify(Some(DataClass::Proprietary), "a partner's data")
        .unwrap();
    drop(log);
    drop(SessionLog::open(&path).unwrap());
    let mut rig = plain(&path, vec![]);
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(rig.run("go"));
    let class = rig.drain().into_iter().find_map(|event| match event.kind {
        EventKind::ModelResolved(decision) => Some(decision.data_class),
        _ => None,
    });
    assert_eq!(class, Some(Some(DataClass::Proprietary)));
}

#[tokio::test]
async fn reasoning_that_followed_a_repaired_place_is_not_sent() {
    let (_dir, path) = scratch();
    let model: harness_ai::ModelId = "acme/large".parse().unwrap();
    let thought = |text: &str| Message {
        role: Role::Assistant,
        content: vec![
            Content::Reasoning {
                text: text.into(),
                opaque: Some(signature(&model)),
            },
            common::text(text),
        ],
        model: Some(model.clone()),
    };
    let mut log = SessionLog::create(&path).unwrap();
    for message in [
        "one".into(),
        thought("before"),
        asks(&["a"]),
        "two".into(),
        thought("after"),
    ] {
        log.import(message).unwrap();
    }
    drop(log);
    let log = SessionLog::open(&path).unwrap();
    let kept: Vec<_> = log
        .points()
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    assert!(has_reasoning(&kept[5..]), "the record keeps it");
    drop(log);
    let stored = fs::read_to_string(&path).unwrap();
    let repair: serde_json::Value = serde_json::from_str(stored.lines().last().unwrap()).unwrap();
    let context: Vec<Message> = serde_json::from_value(repair["context"].clone()).unwrap();
    assert!(has_reasoning(&context[..2]) && !has_reasoning(&context[2..]));
}

#[tokio::test]
async fn sessions_from_every_released_version_still_mean_the_same() {
    let (_dir, path) = scratch();
    let fixture = include_str!("fixtures/session-v1.jsonl");
    for kind in [
        "setup",
        "class",
        "message",
        "started",
        "result",
        "compacted",
        "pin",
        "repaired",
    ] {
        assert!(
            fixture.contains(&format!("\"kind\": \"{kind}\"")),
            "{kind} is not covered"
        );
    }
    fs::write(&path, fixture).unwrap();
    let log = SessionLog::open(&path).unwrap();
    assert!(log.damaged_lines().is_empty());
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        fixture,
        "it needs no repair"
    );
    let sizes = Arc::new(Seen::default());
    let provider = scripted(vec![]);
    let mut config = Config::new(router(""), vec![provider.clone()]);
    config.compactor = Some(sizes.clone());
    // The same instructions and tools, so nothing is measured anew.
    config.system = Some("Be exact.".into());
    let tool = Fake {
        schema: Some(serde_json::json!({"type": "object"})),
        ..echo()
    };
    config.tools = vec![Arc::new(tool)];
    let (send, events) = mpsc::channel(1000);
    let agent = Agent::with_session(config, log, send).unwrap();
    let mut rig = Rig {
        handle: agent.handle(),
        agent,
        events,
        provider,
    };
    let expected = [
        "user: go",
        "reasoning",
        "call: echo",
        "call: echo",
        "error: one",
        "result: two",
        "user: and then",
        "user: mended",
        "model: done",
    ];
    assert_eq!(rig.transcript(), expected);
    rig.run("next").await;
    let request = rig.provider.request(0);
    let sent = ["user: summary", "user: mended", "model: done", "user: next"];
    assert_eq!(transcript(&request.messages), sent);
    assert_eq!(request.model.to_string(), "acme/small");
    let seen = sizes.0.lock().unwrap()[0].clone();
    assert_eq!(seen, "77 [\"paper.txt\"] [\"notes.md\"] Some(Internal)");
}

/// Notes what a compactor is told.
#[derive(Default)]
struct Seen(std::sync::Mutex<Vec<String>>);

impl Compactor for Seen {
    fn compact<'a>(
        &'a self,
        _: Moment,
        view: &'a ContextView<'a>,
    ) -> harness_ai::BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        let list = |files: &std::collections::BTreeSet<String>| {
            format!("{:?}", files.iter().collect::<Vec<_>>())
        };
        let (read, changed) = (list(&view.files.read), list(&view.files.changed));
        let line = format!("{} {read} {changed} {:?}", view.tokens, view.data_class);
        self.0.lock().unwrap().push(line);
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn going_back_does_not_lower_the_data_class() {
    let (_dir, path) = scratch();
    let mut log = SessionLog::create(&path).unwrap();
    log.import("one".into()).unwrap();
    let point = log.points()[0].0;
    log.reclassify(Some(DataClass::Proprietary), "a partner's data")
        .unwrap();
    drop(log);
    for reopened in [SessionLog::open_at, |path: &Path, _| SessionLog::open(path)] {
        let provider = scripted(vec![]);
        let (send, mut events) = mpsc::channel(1000);
        let config = Config::new(router(""), vec![provider]);
        let mut agent = Agent::with_session(config, reopened(&path, point).unwrap(), send).unwrap();
        agent.run(Some("two".into()), RunOptions::default()).await;
        let mut classes =
            std::iter::from_fn(|| events.try_recv().ok()).filter_map(|e| match e.kind {
                EventKind::ModelResolved(decision) => Some(decision.data_class),
                _ => None,
            });
        assert_eq!(classes.next(), Some(Some(DataClass::Proprietary)));
    }
}

#[tokio::test]
async fn nothing_is_claimed_about_calls_whose_end_is_not_the_end_of_the_work() {
    // From elsewhere, or continued from the middle: they may well have run.
    let (_dir, path) = scratch();
    let mut log = SessionLog::create(&path).unwrap();
    log.import(asks(&["a"])).unwrap();
    drop(log);
    let imported = SessionLog::open(&path).unwrap().points();
    let (_dir, path) = scratch();
    plain(&path, vec![calls()]).run("go").await;
    let calls = SessionLog::open(&path).unwrap().points()[1].0;
    let earlier = SessionLog::open_at(&path, calls).unwrap().points();
    for points in [imported, earlier] {
        let messages: Vec<_> = points.into_iter().map(|(_, message)| message).collect();
        let last = transcript(&messages).pop().unwrap();
        assert!(last.contains("no result was recorded"), "{last}");
    }
}
