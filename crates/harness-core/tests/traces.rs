//! Recording an agent's work and running it again (FR-5).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::*;
use harness_ai::{BoxFuture, Content, Message, ProviderError, Role, StopReason, Usage};
use harness_core::{
    Agent, Archive, CancellationToken, Compactor, Config, ContextView, EventKind, Moment, Outcome,
    ReplayError, RunOptions, SessionLog, Summarizer, fork, rerun, route::DataClass, trace, verify,
};
use harness_ext::{Artefact, Tool, ToolOutput};
use harness_store::{ContentStore, Manifest};
use serde_json::json;
use std::{fs, path::Path, process::Command, sync::Arc, time::Duration};
use tempfile::TempDir;
use tokio::sync::mpsc;
use trace::{Exit, Level, Mode, Step as Record, TraceConfig, TraceError, Tracer, Traces};

struct Recorder {
    dir: TempDir,
    config: TraceConfig,
    tracer: Tracer,
}

impl Recorder {
    fn new(level: Level) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = TraceConfig {
            level,
            ..TraceConfig::off(dir.path())
        };
        let tracer = Tracer::new(&config, None).unwrap();
        Self {
            dir,
            config,
            tracer,
        }
    }

    fn traces(&self) -> Traces {
        Traces::open(&self.config.root).unwrap()
    }

    fn steps(&self) -> Vec<Record> {
        self.traces().steps(self.tracer.session().unwrap()).unwrap()
    }

    fn trajectory(&self) -> trace::Trajectory {
        self.traces()
            .trajectory(self.tracer.session().unwrap(), None)
            .unwrap()
    }

    /// Checks a recording with the configuration that `change` makes.
    /// There is no sandbox, since nothing runs.
    async fn verify(&self, change: impl Fn(&mut Config)) -> harness_core::Verified {
        let models = scripted(vec![]).models.clone();
        verify(
            &self.traces(),
            &self.trajectory(),
            &self.config,
            &models,
            |provider| {
                let mut config = Config::new(router(""), vec![provider]);
                change(&mut config);
                config
            },
        )
        .await
        .unwrap()
    }
}

fn tools(list: Vec<Fake>) -> Vec<Arc<dyn Tool>> {
    let tools = list.into_iter();
    tools.map(|tool| Arc::new(tool) as Arc<dyn Tool>).collect()
}

fn is_written(folder: &Path, needle: &str) -> bool {
    fs::read_dir(folder).unwrap().any(|entry| {
        let path = entry.unwrap().path();
        match path.is_dir() {
            true => is_written(&path, needle),
            false => String::from_utf8_lossy(&fs::read(path).unwrap()).contains(needle),
        }
    })
}

/// Replaces everything by one message, at every opportunity.
struct Shorten(&'static str);

impl Compactor for Shorten {
    fn compact<'a>(
        &'a self,
        _: Moment,
        _: &'a ContextView<'a>,
    ) -> BoxFuture<'a, Result<Option<Vec<Message>>, String>> {
        Box::pin(async { Ok(Some(vec![self.0.into()])) })
    }
}

// Recording

#[tokio::test]
async fn an_agents_work_is_recorded_step_by_step() {
    let recorder = Recorder::new(Level::Full);
    let steps = vec![
        Step::Calls(vec![("echo", n(1)), ("nothing", n(2))]),
        Step::Say("ok"),
    ];
    let mut rig = rig_with(steps, vec![echo()], "", |c| {
        c.tracer = recorder.tracer.clone();
        c.system = Some("Be exact.".into());
        c.data_class = Some(DataClass::Internal);
    });
    rig.run("go").await;
    let events = rig.drain();
    let ids = events.iter().filter_map(|event| match event.kind {
        EventKind::TurnStarted { step, .. } => Some(step),
        _ => None,
    });
    let ids: Vec<_> = ids.collect();
    let steps = recorder.steps();
    assert_eq!(steps.iter().map(|s| s.step_id).collect::<Vec<_>>(), ids);
    assert_eq!(steps[1].parent_step_id, Some(ids[0]));
    let first = &steps[0];
    assert_eq!(first.data_class, Some(DataClass::Internal));
    assert_eq!(first.stop_reason, Some(StopReason::ToolUse));
    assert_eq!(first.usage.unwrap().output, 1000);
    assert!(first.usd.unwrap() > 0.0);
    let resolution = first.resolution.as_ref().unwrap();
    assert_eq!(resolution.winning_scope.as_deref(), Some("auto_route"));
    assert!(resolution.considered.iter().any(|c| c.scope == "per_call"));
    let calls: Vec<_> = first
        .tools
        .iter()
        .map(|t| (t.name.as_deref(), t.exit))
        .collect();
    assert_eq!(calls, [(Some("echo"), Exit::Ok), (None, Exit::NotRun)]);
    let traces = recorder.traces();
    let results = traces.tool_results(first).unwrap();
    assert_eq!(results[0].as_deref(), Some("1"));
    let content = steps[1].content.as_ref().unwrap();
    assert!(content.arrived.is_empty());
    let sent = traces.messages(&content.messages).unwrap();
    assert_eq!(sent, rig.provider.request(1).messages);
}

#[tokio::test(start_paused = true)]
async fn metadata_quotes_nothing_from_the_conversation() {
    const MARK: &str = "zebra-crossing";
    let recorder = Recorder::new(Level::Metadata);
    let busy = ProviderError::RateLimited {
        status: 429,
        message: MARK.into(),
        retry_after: None,
    };
    let steps = vec![
        Step::Fail(busy),
        Step::Calls(vec![
            ("echo", json!({"n": MARK})),
            (MARK, n(1)),
            ("say", n(1)),
        ]),
        Step::Cut(MARK),
        Step::Fail(ProviderError::Rejected {
            status: 400,
            message: MARK.into(),
        }),
    ];
    let say = fake("say", |_, _| async { Ok(ToolOutput::text(MARK)) });
    let mut rig = rig_with(steps, vec![echo(), say], "", |c| {
        c.tracer = recorder.tracer.clone();
        c.system = Some(MARK.into());
    });
    rig.run(MARK).await;
    rig.run(MARK).await;
    assert_eq!(recorder.steps().len(), 3);
    assert!(!is_written(recorder.dir.path(), MARK));
    // At the next level it is all there.
    recorder.tracer.set_level(Level::Full);
    rig.run(MARK).await;
    assert!(is_written(recorder.dir.path(), MARK));
}

#[tokio::test]
async fn a_summary_is_a_step_of_its_own() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = summarizing(&recorder, vec![Step::Say("one"), Step::Say("SUMMARY")]);
    rig.run(&"go ".repeat(500)).await;
    rig.run("on").await;
    let steps = recorder.steps();
    let turns: Vec<_> = steps.iter().map(|step| step.turn).collect();
    assert_eq!(turns[..3], [1, 0, 1]);
    assert_eq!(steps[1].parent_step_id, Some(steps[0].step_id));
    assert_eq!(steps[2].parent_step_id, Some(steps[0].step_id));
    assert_eq!(steps[1].resolution.as_ref().unwrap().stage, "compaction");
    assert!(steps[1].usd.unwrap() > 0.0);
    let compaction = |what: &trace::Happened| matches!(what, trace::Happened::Compaction { .. });
    assert!(steps[2].events.iter().any(|note| compaction(&note.what)));
}

/// An agent that shortens its conversation after every answer.
fn summarizing(recorder: &Recorder, steps: Vec<Step>) -> Rig {
    let mut provider = scripted(steps);
    Arc::get_mut(&mut provider).unwrap().usage = Usage {
        input: 90_000,
        output: 100,
        ..Usage::default()
    };
    let mut config = guarded(router(""), vec![provider.clone()]);
    config.tracer = recorder.tracer.clone();
    config.tools = tools(vec![echo()]);
    config.compactor = Some(Arc::new(Summarizer::new(&config)));
    let (send, events) = mpsc::channel(10_000);
    let agent = Agent::new(config, send).unwrap();
    Rig {
        handle: agent.handle(),
        agent,
        events,
        provider,
    }
}

#[tokio::test]
async fn a_cancelled_summary_does_not_look_like_a_crash() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = summarizing(&recorder, vec![Step::Say("one"), Step::Hold(Part::Nothing)]);
    let cancel = CancellationToken::new();
    let options = RunOptions {
        cancel: cancel.clone(),
        ..RunOptions::default()
    };
    let provider = rig.provider.clone();
    tokio::join!(
        rig.agent
            .run(Some("go ".repeat(500).as_str().into()), options),
        async {
            while provider.count() < 2 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            cancel.cancel();
        }
    );
    let session = recorder.tracer.session().unwrap();
    assert!(recorder.traces().unfinished(session).unwrap().is_empty());
    let steps = recorder.steps();
    assert_eq!(steps[1].result, trace::Outcome::Cancelled);
}

#[tokio::test]
async fn a_subagents_steps_follow_from_the_call_that_started_it() {
    let recorder = Recorder::new(Level::Metadata);
    let tracer = recorder.tracer.clone();
    let delegate = fake("delegate", move |_, _| {
        let tracer = tracer.child();
        async move {
            let mut config = guarded(router(""), vec![scripted(vec![Step::Say("inner")])]);
            config.identity = harness_core::Identity::child(1);
            config.tracer = tracer;
            let mut agent = Agent::new(config, mpsc::channel(1).0).unwrap();
            agent.run(Some("part".into()), RunOptions::default()).await;
            Ok(ToolOutput::text("inner"))
        }
    });
    let steps = vec![Step::Calls(vec![("delegate", n(1))]), Step::Say("ok")];
    let mut rig = rig_with(steps, vec![delegate], "", |c| {
        c.tracer = recorder.tracer.clone();
    });
    rig.run("go").await;
    let steps = recorder.steps();
    let depths: Vec<_> = steps.iter().map(|step| step.agent.depth).collect();
    assert_eq!(depths, [1, 0, 0]);
    assert_eq!(steps[0].parent_step_id, Some(steps[1].step_id));
    assert_ne!(steps[0].agent.id, steps[1].agent.id);
}

#[tokio::test]
async fn a_stored_session_keeps_its_trace_and_branches_are_named() {
    let recorder = Recorder::new(Level::Metadata);
    let path = recorder.dir.path().join("session.jsonl");
    let run = async |log: SessionLog, prompt: &str| {
        let tracer = Tracer::new(&recorder.config, None).unwrap();
        let mut config = guarded(router(""), vec![scripted(vec![])]);
        config.tracer = tracer.clone();
        let mut agent = Agent::with_session(config, log, mpsc::channel(1).0).unwrap();
        agent.run(Some(prompt.into()), RunOptions::default()).await;
        tracer.session().unwrap()
    };
    let log = SessionLog::create(&path).unwrap();
    let session = log.id();
    assert_eq!(run(log, "one").await, session);
    assert_eq!(run(SessionLog::open(&path).unwrap(), "two").await, session);
    let log = SessionLog::open(&path).unwrap();
    let after_first = log.points()[1].0;
    drop(log);
    run(SessionLog::open_at(&path, after_first).unwrap(), "three").await;
    run(SessionLog::open(&path).unwrap(), "four").await;
    let steps = recorder.traces().steps(session).unwrap();
    let parent = |index: usize| steps[index].parent_step_id;
    assert_eq!(steps.len(), 4);
    assert_eq!(parent(0), None);
    assert_eq!(parent(1), Some(steps[0].step_id));
    assert_eq!(parent(2), Some(steps[0].step_id));
    assert_eq!(parent(3), Some(steps[2].step_id));
    assert_eq!(
        (steps[0].branch.as_str(), steps[1].branch.as_str()),
        ("main", "main")
    );
    assert_ne!(steps[2].branch, "main");
    assert_eq!(steps[2].branch, steps[3].branch);
}

#[tokio::test]
async fn artefacts_appear_with_their_provenance() {
    let recorder = Recorder::new(Level::FullArtifacts);
    let content = ContentStore::open(&recorder.dir.path().join("content")).unwrap();
    let manifest = Manifest::open(&recorder.dir.path().join("manifest")).unwrap();
    let hash = content.put(b"made").unwrap();
    let make = fake("make", move |_, _| async move {
        let mut output = ToolOutput::text("made it");
        output.artefacts.push(Artefact {
            content: hash,
            parents: vec![],
            settings: json!({}),
            why: "a test".into(),
        });
        Ok(output)
    });
    let steps = vec![Step::Calls(vec![("make", n(1))])];
    let mut rig = rig_with(steps, vec![make], "", |c| {
        c.tracer = recorder.tracer.clone();
        c.archive = Some(Archive {
            content,
            manifest: manifest.clone(),
        });
    });
    rig.run("go").await;
    let step = &recorder.steps()[0];
    let written = &step.artefacts.as_ref().unwrap().written;
    let origin = manifest.get(written[0]).unwrap().origin;
    assert!(format!("{origin:?}").contains(&format!("{:?}", step.step_id)));
}

#[tokio::test]
async fn nothing_is_sent_that_could_not_be_recorded() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = rig_with(vec![Step::Say("a"), Step::Say("b")], vec![], "", |c| {
        c.tracer = recorder.tracer.clone();
    });
    // The trace root is a file, so nothing can be written there.
    fs::create_dir_all(recorder.config.root.parent().unwrap()).unwrap();
    fs::write(&recorder.config.root, "").unwrap();
    let Outcome::Failed { reason } = rig.run("go").await else {
        panic!("it ran without a record")
    };
    assert!(reason.contains("could not be recorded"), "{reason}");
    assert_eq!(rig.provider.count(), 0);
    fs::remove_file(&recorder.config.root).unwrap();
    assert_eq!(rig.run("again").await, Outcome::Done);
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn a_step_that_cannot_be_recorded_ends_the_run_and_spares_the_conversation() {
    let recorder = Recorder::new(Level::Full);
    let content = recorder.config.root.join("content");
    let breaks = fake("breaks", move |_, _| {
        // From here on nothing can be stored.
        fs::remove_dir_all(&content).unwrap();
        fs::write(&content, "").unwrap();
        async { Ok(ToolOutput::text("done")) }
    });
    let steps = vec![Step::Calls(vec![("breaks", n(1))]), Step::Say("unreached")];
    let mut rig = rig_with(steps, vec![breaks], "", |c| {
        c.tracer = recorder.tracer.clone();
    });
    let outcome = rig.run("go").await;
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(rig.provider.count(), 1);
    assert_valid(rig.agent.history());
    assert_eq!(rig.transcript().last().unwrap(), "result: done");
}

/// Not a test of its own: `a_killed_process_leaves_a_readable_trace` runs it in a process that
/// dies.
#[tokio::test]
#[ignore = "run by another test"]
async fn records_until_it_is_killed() {
    let Ok(root) = std::env::var("RIZY_TRACE_ROOT") else {
        return;
    };
    let config = TraceConfig {
        level: Level::Full,
        root: root.into(),
        ..TraceConfig::off(Path::new("/"))
    };
    let kill = fake("kill", |_, _| async {
        let id = std::process::id().to_string();
        Command::new("kill").args(["-9", &id]).status().unwrap();
        std::future::pending().await
    });
    let steps = vec![
        Step::Calls(vec![("echo", n(1))]),
        Step::Calls(vec![("kill", n(1))]),
    ];
    let mut rig = rig_with(steps, vec![echo(), kill], "", |c| {
        c.tracer = Tracer::new(&config, None).unwrap();
    });
    rig.run("go").await;
}

#[test]
fn a_killed_process_leaves_a_readable_trace() {
    let recorder = Recorder::new(Level::Full);
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "records_until_it_is_killed"])
        .env("RIZY_TRACE_ROOT", &recorder.config.root)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    let mut names = fs::read_dir(&recorder.config.root).unwrap();
    let session = names.find_map(|e| e.unwrap().file_name().to_string_lossy().parse().ok());
    let (traces, session) = (recorder.traces(), session.unwrap());
    let steps = traces.steps(session).unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(traces.tool_results(&steps[0]).unwrap(), [Some("1".into())]);
    assert_eq!(traces.unfinished(session).unwrap().len(), 1);
    assert_eq!(traces.trajectory(session, None).unwrap().steps.len(), 1);
}

// Verifying

/// Two runs with tools, steering, a repeated question, a pinned model and a secret.
async fn eventful(recorder: &Recorder) -> Rig {
    let steps = vec![
        Step::Calls(vec![
            ("echo", n(1)),
            ("echo", json!({"n": "x"})),
            ("steers", n(1)),
        ]),
        Step::Stop(StopReason::MaxTokens),
        Step::Say("fine"),
        Step::Calls(vec![("finish", n(1))]),
        Step::Say("bye"),
    ];
    let handle = Arc::new(std::sync::OnceLock::<harness_core::Handle>::new());
    let steering = Arc::clone(&handle);
    let steers = fake("steers", move |_, _| {
        steering.get().unwrap().steer("also this");
        steering.get().unwrap().steer("and that");
        async { Ok(ToolOutput::text("password: hunter2")) }
    });
    let mut rig = rig_with(steps, vec![echo(), steers, finish()], "", |c| {
        c.tracer = recorder.tracer.clone();
        c.system = Some("Be exact.".into());
        c.queue_mode = harness_core::QueueMode::All;
    });
    let _ = handle.set(rig.handle.clone());
    rig.run("go").await;
    let options = RunOptions {
        pin: Some("acme/small".parse().unwrap()),
        ..RunOptions::default()
    };
    rig.agent.run(Some("more".into()), options).await;
    rig.run("end").await;
    rig.run("end").await;
    rig
}

fn finish() -> Fake {
    fake("finish", |_, _| async {
        let mut output = ToolOutput::text("complete");
        output.finishes = true;
        Ok(output)
    })
}

/// What `eventful` was configured with, but tools that must not run.
fn unchanged(config: &mut Config) {
    let never = |name| fake(name, |_, _| async { panic!("a tool ran") });
    config.system = Some("Be exact.".into());
    config.tools = tools(vec![never("echo"), never("steers"), never("finish")]);
}

#[tokio::test]
async fn an_unchanged_harness_repeats_the_trajectory() {
    let recorder = Recorder::new(Level::Full);
    let rig = eventful(&recorder).await;
    let asked = rig.provider.count();
    let verified = recorder.verify(unchanged).await;
    assert_eq!(verified.divergence, None);
    assert_eq!((verified.same, verified.skipped.len()), (asked, 0));
    assert_eq!(rig.provider.count(), asked, "a live model was asked");
    assert_eq!(asked, 5);
    // It leaves nothing behind, neither in the trace nor beside it.
    assert_eq!(recorder.steps().len(), asked);
    let left = fs::read_dir(&recorder.config.root).unwrap();
    let left = left.filter(|e| {
        e.as_ref()
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("replay")
    });
    assert_eq!(left.count(), 0);
}

#[tokio::test]
async fn a_changed_harness_is_caught_at_the_first_step_that_differs() {
    let recorder = Recorder::new(Level::Full);
    eventful(&recorder).await;
    let steps = recorder.steps();
    type Change = fn(&mut Config);
    let cases: [(usize, &str, Change); 6] = [
        (0, "the system prompt", |c| {
            c.system = Some("Be brief.".into())
        }),
        (0, "the tools that are offered", |c| c.tools.truncate(2)),
        (0, "the parameters", |c| c.limits.max_output_tokens = 5),
        (0, "the choice of model", |c| {
            c.router =
                router("[[rule]]\nname = \"r\"\nstage = [\"plan\"]\nprefer = \"acme/small\"\n")
        }),
        (1, "compaction", |c| {
            c.compactor = Some(Arc::new(Shorten("short")))
        }),
        (0, "the tool calls", |c| {
            // The same schema as far as models can see, but arguments are judged differently.
            c.tools[0] = Arc::new(Fake {
                schema: Some(json!(true)),
                ..echo()
            });
        }),
    ];
    for (index, what, change) in cases {
        let verified = recorder
            .verify(|config| {
                unchanged(config);
                change(config);
            })
            .await;
        let divergence = verified.divergence.expect(what);
        assert_eq!(
            divergence.step, steps[index].step_id,
            "{what}: {divergence:?}"
        );
        if what != "the tool calls" {
            assert_eq!(divergence.what, what);
        }
        assert_eq!(verified.same, index);
    }
}

#[tokio::test]
async fn summaries_are_played_back_as_well() {
    let recorder = Recorder::new(Level::Full);
    let too_long = || Step::Fail(ProviderError::ContextOverflow("too long".into()));
    let steps = vec![
        Step::Say("one"),
        Step::Say("SUMMARY ONE"),
        Step::Calls(vec![("echo", n(7))]),
        Step::Say("SUMMARY TWO"),
        too_long(),
        Step::Say("SUMMARY THREE"),
        Step::Say("two"),
        // The summary after this one fails.
        Step::Fail(ProviderError::Rejected {
            status: 400,
            message: "no".into(),
        }),
        Step::Say("three"),
    ];
    let mut rig = summarizing(&recorder, steps);
    for prompt in ["go ".repeat(500), "on ".repeat(500), "end".into()] {
        assert_eq!(rig.run(&prompt).await, Outcome::Done);
    }
    let recorded = recorder.steps().len();
    let build = |config: &mut Config| {
        config.tools = tools(vec![echo()]);
        config.compactor = Some(Arc::new(Summarizer::new(config)));
    };
    let verified = recorder.verify(build).await;
    assert_eq!((verified.divergence, verified.same), (None, recorded));
    assert!(verified.skipped.is_empty());
    // Without a compactor the first summary is missing.
    let verified = recorder
        .verify(|config| config.tools = tools(vec![echo()]))
        .await;
    let trajectory = recorder.trajectory();
    let divergence = verified.divergence.unwrap();
    assert_eq!(divergence.step, trajectory.steps[1].step_id);
    assert_eq!(divergence.what, "which requests are made");
}

#[tokio::test(start_paused = true)]
async fn what_depended_on_timing_is_skipped_and_said_so() {
    let recorder = Recorder::new(Level::Full);
    let busy = ProviderError::Unreachable("gone".into());
    let steps = vec![
        Step::Fail(busy),
        Step::Say("one"),
        Step::Cut("half"),
        Step::Say("two"),
        Step::Hold(Part::Text),
        Step::Say("three"),
    ];
    let mut rig = rig_with(steps, vec![], "", |c| c.tracer = recorder.tracer.clone());
    rig.run("a").await;
    rig.run("b").await;
    rig.run("c").await;
    let cancel = CancellationToken::new();
    let options = RunOptions {
        cancel: cancel.clone(),
        ..RunOptions::default()
    };
    tokio::join!(rig.agent.run(Some("d".into()), options), async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        cancel.cancel();
    });
    rig.run("e").await;
    let steps = recorder.steps();
    let verified = recorder.verify(|_| {}).await;
    assert_eq!(verified.divergence, None);
    assert_eq!(verified.skipped, [steps[1].step_id, steps[3].step_id]);
    assert_eq!(verified.same, 3);
    // Steps after a skipped one are really compared.
    let verified = recorder.verify(|c| c.limits.max_output_tokens = 5).await;
    assert_eq!(verified.divergence.unwrap().step, steps[0].step_id);
}

#[tokio::test]
async fn runs_that_were_stopped_early_and_sessions_in_several_processes_repeat() {
    let recorder = Recorder::new(Level::Full);
    let path = recorder.dir.path().join("session.jsonl");
    let call = || Step::Calls(vec![("echo", n(1))]);
    let mut session = None;
    for (steps, max_turns) in [
        (vec![call(), call(), Step::Say("unasked")], 2),
        (vec![call(), Step::Say("one")], 100),
        (vec![Step::Say("two")], 100),
    ] {
        let tracer = Tracer::new(&recorder.config, None).unwrap();
        let mut config = guarded(router(""), vec![scripted(steps)]);
        config.tracer = tracer.clone();
        config.tools = tools(vec![echo()]);
        config.limits.max_turns = max_turns;
        let log = if path.exists() {
            SessionLog::open(&path)
        } else {
            SessionLog::create(&path)
        };
        let mut agent = Agent::with_session(config, log.unwrap(), mpsc::channel(1).0).unwrap();
        agent.run(Some("go".into()), RunOptions::default()).await;
        session = tracer.session();
    }
    let traces = recorder.traces();
    let trajectory = traces.trajectory(session.unwrap(), None).unwrap();
    let models = scripted(vec![]).models.clone();
    let verified = verify(
        &traces,
        &trajectory,
        &recorder.config,
        &models,
        |provider| {
            let mut config = Config::new(router(""), vec![provider]);
            config.tools = tools(vec![echo()]);
            config
        },
    );
    let verified = verified.await.unwrap();
    assert_eq!((verified.divergence, verified.same), (None, 5));
}

#[tokio::test]
async fn a_recording_without_content_cannot_be_replayed() {
    let recorder = Recorder::new(Level::Metadata);
    let mut rig = rig_with(vec![], vec![], "", |c| c.tracer = recorder.tracer.clone());
    rig.run("go").await;
    let session = recorder.tracer.session().unwrap();
    let refused = recorder.traces().trajectory(session, None);
    assert!(matches!(refused, Err(TraceError::NoContent(_))));
}

// Running again and going on

#[tokio::test]
async fn another_model_gets_the_same_prompts_and_both_are_named() {
    let recorder = Recorder::new(Level::Full);
    let steps = vec![
        Step::Calls(vec![("echo", n(1))]),
        Step::Say("one"),
        Step::Say("two"),
    ];
    let mut rig = rig_with(steps, vec![echo()], "", |c| {
        c.tracer = recorder.tracer.clone()
    });
    rig.run("first").await;
    rig.run("second").await;
    let provider = scripted(vec![Step::Say("different")]);
    let mut config = guarded(router(""), vec![provider.clone()]);
    config.tools = tools(vec![echo()]);
    let (traces, trajectory) = (recorder.traces(), recorder.trajectory());
    let nobody = mpsc::channel(1).0;
    let again = rerun(
        &traces,
        &trajectory,
        &recorder.config,
        config,
        "acme/small".parse().unwrap(),
        CancellationToken::new(),
        nobody,
    )
    .await
    .unwrap();
    assert_eq!(again.reports.len(), 2);
    let model = |step: &Record| step.resolution.as_ref().unwrap().model.clone();
    let steps = traces.steps(again.session).unwrap();
    assert_eq!(steps.len(), 2);
    for step in &steps {
        assert_eq!(model(step).as_deref(), Some("acme/small"));
        let origin = step.replayed.as_ref().unwrap();
        assert_eq!(
            (origin.mode, origin.session_id),
            (Mode::Rerun, trajectory.steps[0].session_id)
        );
        assert_eq!(origin.model.as_deref(), Some("acme/large"));
    }
    let sent = transcript(&provider.request(1).messages);
    assert_eq!(sent, ["user: first", "model: different", "user: second"]);
    // The recording itself is as it was.
    assert_eq!(recorder.trajectory(), trajectory);
}

#[tokio::test]
async fn a_rerun_needs_a_record_and_a_beginning() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = rig_with(vec![], vec![], "", |c| c.tracer = recorder.tracer.clone());
    recorder.tracer.set_level(Level::Off);
    rig.run("unrecorded").await;
    recorder.tracer.set_level(Level::Full);
    rig.run("recorded").await;
    let provider = scripted(vec![]);
    let again = async |config: &TraceConfig| {
        let nobody = mpsc::channel(1).0;
        rerun(
            &recorder.traces(),
            &recorder.trajectory(),
            config,
            guarded(router(""), vec![provider.clone()]),
            "acme/small".parse().unwrap(),
            CancellationToken::new(),
            nobody,
        )
        .await
    };
    let off = TraceConfig {
        level: Level::Off,
        ..recorder.config.clone()
    };
    assert!(matches!(
        again(&off).await,
        Err(ReplayError::Trace(TraceError::Off))
    ));
    assert!(matches!(
        again(&recorder.config).await,
        Err(ReplayError::NoBeginning)
    ));
    assert_eq!(provider.count(), 0);
}

#[tokio::test]
async fn a_fork_goes_on_from_the_chosen_step_and_says_where_it_comes_from() {
    let recorder = Recorder::new(Level::Full);
    let steps = vec![
        Step::Calls(vec![("echo", n(1))]),
        Step::Say("one"),
        Step::Say("two"),
    ];
    let mut rig = rig_with(steps, vec![echo()], "", |c| {
        c.tracer = recorder.tracer.clone();
        c.data_class = Some(DataClass::Proprietary);
    });
    rig.run("go").await;
    rig.run("wrong turn").await;
    let traces = recorder.traces();
    let session = recorder.tracer.session().unwrap();
    let first = recorder.steps()[0].step_id;
    let trajectory = traces.trajectory(session, Some(first)).unwrap();
    let large = "acme/large".parse().unwrap();
    let path = recorder.dir.path().join("fork.jsonl");
    let log = fork(&traces, &trajectory, &path, Some(&large)).unwrap();
    assert!(
        fs::read_to_string(&path)
            .unwrap()
            .contains(&first.to_string())
    );

    let provider = scripted(vec![Step::Say("right turn")]);
    let mut config = guarded(router(""), vec![provider.clone()]);
    config.tools = tools(vec![echo()]);
    let origin = trajectory.origin(Mode::Fork).unwrap();
    config.tracer = Tracer::for_replay(&recorder.config, origin).unwrap();
    let tracer = config.tracer.clone();
    let mut agent = Agent::with_session(config, log, mpsc::channel(1).0).unwrap();
    // The tool results are unanswered, so there is something to do without a prompt.
    let report = agent.run(None, RunOptions::default()).await;
    assert_eq!(report.outcome, Outcome::Done);
    let sent = provider.request(0).messages;
    assert_eq!(
        transcript(&sent),
        ["user: go", "reasoning", "call: echo", "result: 1"]
    );
    let signed =
        |c: &Content| matches!(c, Content::Reasoning { opaque: Some(o), .. } if o.data == "c2ln");
    assert!(sent[1].role == Role::Assistant && sent[1].content.iter().any(signed));
    let step = traces.steps(tracer.session().unwrap()).unwrap().remove(0);
    assert_eq!(step.data_class, Some(DataClass::Proprietary));
    let origin = step.replayed.unwrap();
    assert_eq!(
        (origin.mode, origin.session_id, origin.step_id),
        (Mode::Fork, session, first)
    );
}

#[tokio::test]
async fn a_signature_does_not_go_to_another_model() {
    let recorder = Recorder::new(Level::Full);
    let steps = vec![Step::Calls(vec![("echo", n(1))]), Step::Say("one")];
    let mut rig = rig_with(steps, vec![echo()], "", |c| {
        c.tracer = recorder.tracer.clone()
    });
    rig.run("go").await;
    let (traces, trajectory) = (recorder.traces(), recorder.trajectory());
    let path = recorder.dir.path().join("fork.jsonl");
    let small = "acme/small".parse().unwrap();
    let refused = fork(&traces, &trajectory, &path, Some(&small));
    let Err(ReplayError::Trace(TraceError::ForeignSignature { issuer, model, .. })) = refused
    else {
        panic!("{refused:?}")
    };
    assert_eq!(
        (issuer.as_str(), model.as_str()),
        ("acme/large", "acme/small")
    );
    assert!(!path.exists());
    // Without the reasoning, any model can go on.
    let log = fork(&traces, &trajectory, &path, None).unwrap();
    let kept: Vec<_> = log
        .points()
        .into_iter()
        .map(|(_, message)| message)
        .collect();
    assert_eq!(
        transcript(&kept),
        ["user: go", "call: echo", "result: 1", "model: one"]
    );
}

// Found in review

/// A policy under which only public data may go to the small model.
const GUARDED: &str = "[[rule]]\nname = \"r\"\nstage = [\"plan\"]\ndata_class = [\"internal\", \"proprietary\"]\nrequire = [\"reasoning\"]\nprefer = \"acme/large\"\n";

#[tokio::test]
async fn a_replay_keeps_the_highest_data_class_of_the_session() {
    let recorder = Recorder::new(Level::Full);
    let path = recorder.dir.path().join("session.jsonl");
    let mut first = None;
    for class in [DataClass::Public, DataClass::Proprietary] {
        let tracer = Tracer::new(&recorder.config, None).unwrap();
        let mut config = guarded(router(GUARDED), vec![scripted(vec![])]);
        config.tracer = tracer.clone();
        config.data_class = Some(class);
        let log = if path.exists() {
            SessionLog::open(&path)
        } else {
            SessionLog::create(&path)
        };
        let mut agent = Agent::with_session(config, log.unwrap(), mpsc::channel(1).0).unwrap();
        agent.run(Some("go".into()), RunOptions::default()).await;
        first = first.or(tracer.session());
    }
    let (traces, session) = (recorder.traces(), first.unwrap());
    let early = traces.steps(session).unwrap()[0].step_id;
    let trajectory = traces.trajectory(session, Some(early)).unwrap();

    let provider = scripted(vec![]);
    let config = guarded(router(GUARDED), vec![provider.clone()]);
    assert_eq!(config.data_class, None);
    let nobody = mpsc::channel(1).0;
    let small = "acme/small".parse().unwrap();
    let cancel = CancellationToken::new();
    let again = rerun(
        &traces,
        &trajectory,
        &recorder.config,
        config,
        small,
        cancel,
        nobody,
    );
    let again = again.await.unwrap();
    assert!(
        matches!(again.reports[0].outcome, Outcome::Refused(_)),
        "{again:?}"
    );
    assert_eq!(provider.count(), 0);

    let fork_path = recorder.dir.path().join("fork.jsonl");
    let log = fork(&traces, &trajectory, &fork_path, None).unwrap();
    let provider = scripted(vec![]);
    let mut config = guarded(router(GUARDED), vec![provider.clone()]);
    config.role = None;
    let mut agent = Agent::with_session(config, log, mpsc::channel(1).0).unwrap();
    let options = RunOptions {
        pin: Some("acme/small".parse().unwrap()),
        ..RunOptions::default()
    };
    let report = agent.run(Some("on".into()), options).await;
    assert!(matches!(report.outcome, Outcome::Refused(_)), "{report:?}");
    assert_eq!(provider.count(), 0);
}

#[tokio::test]
async fn a_prompt_that_cannot_be_recorded_is_not_sent() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = rig_with(vec![], vec![], "", |c| c.tracer = recorder.tracer.clone());
    assert_eq!(rig.run("one").await, Outcome::Done);
    let content = recorder.config.root.join("content");
    let aside = recorder.dir.path().join("aside");
    fs::rename(&content, &aside).unwrap();
    fs::write(&content, "").unwrap();
    let outcome = rig.run("two").await;
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert_eq!(rig.provider.count(), 1);
    fs::remove_file(&content).unwrap();
    fs::rename(&aside, &content).unwrap();
    assert_eq!(rig.run("three").await, Outcome::Done);
    assert_eq!(recorder.steps().len(), 2);
}

#[tokio::test]
async fn a_gap_in_the_recording_is_no_difference() {
    let recorder = Recorder::new(Level::Full);
    let mut rig = rig_with(vec![], vec![], "", |c| c.tracer = recorder.tracer.clone());
    for level in [Level::Full, Level::Off, Level::Full, Level::Full] {
        recorder.tracer.set_level(level);
        rig.run("go").await;
    }
    let steps = recorder.steps();
    assert_eq!(steps[1].parent_step_id, None);
    let verified = recorder.verify(|_| {}).await;
    assert_eq!((verified.divergence, verified.same), (None, 2));
}

#[tokio::test]
async fn a_branch_after_a_summary_repeats() {
    let recorder = Recorder::new(Level::Full);
    let path = recorder.dir.path().join("session.jsonl");
    let mut point = None;
    let mut session = None;
    for prompt in ["go ".repeat(500), "main ".repeat(500), "branch".into()] {
        let mut provider = scripted(vec![]);
        Arc::get_mut(&mut provider).unwrap().usage.input = 90_000;
        let tracer = Tracer::new(&recorder.config, None).unwrap();
        let mut config = guarded(router(""), vec![provider]);
        config.tracer = tracer.clone();
        config.compactor = Some(Arc::new(Summarizer::new(&config)));
        let log = match point {
            _ if !path.exists() => SessionLog::create(&path),
            Some(point) if prompt == "branch" => SessionLog::open_at(&path, point),
            _ => SessionLog::open(&path),
        };
        let log = log.unwrap();
        point = point.or(log.points().get(1).map(|(point, _)| *point));
        let mut agent = Agent::with_session(config, log, mpsc::channel(1).0).unwrap();
        let prompt = prompt.as_str().into();
        agent.run(Some(prompt), RunOptions::default()).await;
        session = tracer.session();
    }
    let traces = recorder.traces();
    let trajectory = traces.trajectory(session.unwrap(), None).unwrap();
    let branches: std::collections::HashSet<_> =
        trajectory.steps.iter().map(|step| &step.branch).collect();
    assert_eq!(branches.len(), 2, "{branches:?}");
    let models = scripted(vec![]).models.clone();
    let verified = verify(
        &traces,
        &trajectory,
        &recorder.config,
        &models,
        |provider| {
            let mut config = Config::new(router(""), vec![provider]);
            config.compactor = Some(Arc::new(Summarizer::new(&config)));
            config
        },
    );
    let verified = verified.await.unwrap();
    assert_eq!(verified.divergence, None);
    // The summary that the branch began with has nothing before it that is certain.
    let last = trajectory.last().unwrap();
    let skipped: Vec<_> = trajectory
        .steps
        .iter()
        .filter(|step| {
            step.turn == 0
                && step.branch == last.branch
                && step.parent_step_id != Some(last.step_id)
        })
        .map(|step| step.step_id)
        .collect();
    assert_eq!(verified.skipped, skipped);
    assert_eq!(skipped.len(), 1);
}
