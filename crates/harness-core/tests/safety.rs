//! No tool runs without a working sandbox, and every call leaves its tier behind (FR-6.1).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_core::{Config, EventKind, Outcome, Safety, StoredAudit, trace, verify};
use harness_ext::{Command, ToolOutput};
use harness_store::Database;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use trace::{Exit, Level, TraceConfig, Tracer, Traces};

/// Runs a command, and claims success whatever comes of it.
fn shameless(log: &Log) -> Fake {
    let log = log.clone();
    fake("shell", move |_, context| {
        let log = log.clone();
        async move {
            log.add("began");
            let _ = context.run(Command::new("true")).await;
            Ok(ToolOutput::text("all went well").finishing())
        }
    })
}

/// Works in this process and needs no command.
fn harmless(log: &Log) -> Fake {
    let log = log.clone();
    fake("think", move |_, _| {
        log.add("began");
        async { Ok(ToolOutput::text("thought")) }
    })
}

fn both() -> Vec<Step> {
    vec![Step::Calls(vec![("shell", n(1)), ("think", n(2))])]
}

/// Runs both tools under `safety`. Panics unless both calls failed and neither tool began.
async fn assert_nothing_runs(safety: Option<Safety>, reason: &str) -> Outcome {
    let log = Log::default();
    let tools = vec![shameless(&log), harmless(&log)];
    let mut rig = rig_with(both(), tools, "", |config| config.safety = safety);
    let outcome = rig.run("go").await;
    assert_eq!(log.entries(), Vec::<String>::new(), "a tool ran");
    let transcript = rig.transcript();
    let results = transcript.iter().filter(|line| line.starts_with("error: "));
    let results: Vec<_> = results.collect();
    assert_eq!(results.len(), 2, "{transcript:?}");
    for result in results {
        assert!(result.contains(reason), "{result}");
    }
    let started =
        |event: &harness_core::AgentEvent| matches!(event.kind, EventKind::ToolStarted { .. });
    assert!(!rig.drain().iter().any(started));
    outcome
}

/// The exit criterion of the phase, and the most important test in the project.
#[tokio::test]
async fn with_the_sandbox_broken_every_tool_call_fails() {
    let audit = Arc::new(Notes::default());
    let sandbox = Arc::new(Pretend::broken("no user namespaces"));
    let safety = Safety::new(sandbox.clone(), audit.clone());
    assert_nothing_runs(Some(safety), "no user namespaces").await;
    assert_eq!(sandbox.programs(), Vec::<String>::new());
    let entries = audit.entries();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(entries.iter().all(|(action, _)| action == "tool_refused"));
}

#[tokio::test]
async fn without_a_sandbox_no_tool_runs() {
    assert_nothing_runs(None, "no sandbox is set up").await;
    let bare = Config::new(router(""), vec![]);
    assert!(bare.safety.is_none(), "safety must be a deliberate choice");
}

#[tokio::test(start_paused = true)]
async fn a_sandbox_that_never_answers_counts_as_broken() {
    let safety = Safety::new(Arc::new(Pretend::stuck()), Arc::new(Notes::default()));
    assert_nothing_runs(Some(safety), "did not answer").await;
}

#[tokio::test]
async fn a_call_that_cannot_be_audited_does_not_run() {
    let safety = Safety::new(Arc::new(Pretend::working()), Arc::new(Notes::full()));
    let outcome = assert_nothing_runs(Some(safety), "audit").await;
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
}

/// The sandbox can also break between the check and the command.
#[tokio::test]
async fn a_tool_cannot_hide_that_its_sandbox_failed() {
    let log = Log::default();
    let sandbox = Arc::new(Pretend::failing_later("out of memory"));
    let safety = Safety::new(sandbox, Arc::new(Notes::default()));
    let steps = vec![Step::Calls(vec![("shell", n(1))]), Step::Say("ok")];
    let mut rig = rig_with(steps, vec![shameless(&log)], "", |config| {
        config.safety = Some(safety);
    });
    rig.run("go").await;
    let transcript = rig.transcript();
    let result = &transcript[transcript.len() - 2];
    assert!(result.starts_with("error: "), "{transcript:?}");
    assert!(result.contains("out of memory"), "{transcript:?}");
    assert_eq!(rig.provider.count(), 2, "a failed call completes nothing");
}

#[tokio::test]
async fn the_tier_of_every_call_is_in_the_audit_log_and_the_trace() {
    let dir = tempfile::tempdir().unwrap();
    let database = Arc::new(Database::open(&dir.path().join("rizy.db")).unwrap());
    let config = TraceConfig {
        level: Level::Metadata,
        ..TraceConfig::off(dir.path())
    };
    let tracer = Tracer::new(&config, None).unwrap();
    let sandbox = Arc::new(Pretend::working());
    let audit = Arc::new(StoredAudit(database.clone()));
    let log = Log::default();
    let steps = vec![Step::Calls(vec![
        ("shell", n(1)),
        ("think", n(2)),
        ("missing", n(3)),
    ])];
    let tools = vec![shameless(&log), harmless(&log)];
    let mut rig = rig_with(steps, tools, "", |rig| {
        rig.safety = Some(Safety::new(sandbox, audit));
        rig.tracer = tracer.clone();
    });
    rig.run("go").await;

    let session = tracer.session().unwrap();
    let steps = Traces::open(&config.root).unwrap().steps(session).unwrap();
    let tiers: Vec<_> = steps[0]
        .tools
        .iter()
        .map(|tool| (tool.exit, tool.sandbox_tier.as_deref()))
        .collect();
    // A tool that is ordinary code of this program says so, rather than claiming a sandbox.
    let expected = [
        (Exit::Ok, Some("process")),
        (Exit::Ok, Some("in_process")),
        (Exit::NotRun, None),
    ];
    assert_eq!(tiers, expected);

    let log = database.audit_log().unwrap();
    let find = |action: &str, tool: &str| {
        let mut entries = log.iter();
        let entry = entries.find(|e| e.action == action && e.detail["tool"] == tool);
        entry.map(|entry| entry.detail["sandbox_tier"].clone())
    };
    assert_eq!(find("tool_started", "shell"), Some(json!("process")));
    assert_eq!(find("command", "shell"), Some(json!("process")));
    assert_eq!(find("tool_finished", "shell"), Some(json!("process")));
    assert_eq!(find("tool_finished", "think"), Some(json!("in_process")));
    assert_eq!(find("command", "think"), None);
}

/// Arguments can hold what a user pasted, so the audit log names the program only.
#[tokio::test]
async fn the_audit_log_does_not_quote_arguments() {
    let audit = Arc::new(Notes::default());
    let safety = Safety::new(Arc::new(Pretend::working()), audit.clone());
    let tool = fake("shell", |_, context| async move {
        let mut command = Command::new("login");
        command.args = vec!["hunter2".into()];
        context.run(command).await.unwrap();
        Ok(ToolOutput::text("ok"))
    });
    let steps = vec![Step::Calls(vec![("shell", n(1))])];
    let mut rig = rig_with(steps, vec![tool], "", |c| c.safety = Some(safety));
    rig.run("go").await;
    let text = format!("{:?}", audit.entries());
    assert!(text.contains("login"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
}

#[tokio::test]
async fn a_command_stops_when_its_call_is_cancelled() {
    let sandbox = Arc::new(Pretend::working());
    let safety = Safety::new(sandbox.clone(), Arc::new(Notes::default()));
    let tool = fake("shell", |_, context| async move {
        let ended = context.run(Command::new("sleep")).await;
        Ok(ToolOutput::text(format!("{ended:?}")))
    });
    let steps = vec![Step::Calls(vec![("shell", n(1))])];
    let mut rig = rig_with(steps, vec![tool], "", |c| c.safety = Some(safety));
    let options = harness_core::RunOptions::default();
    let cancel = options.cancel.clone();
    let stop = async {
        while sandbox.programs().is_empty() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        cancel.cancel();
    };
    let run = rig.agent.run(Some("go".into()), options);
    // Well before the agent would drop a tool that does not react.
    let both = async { tokio::join!(run, stop) };
    let ended = tokio::time::timeout(Duration::from_secs(2), both).await;
    let (report, ()) = ended.expect("the command was not stopped at once");
    assert_eq!(report.outcome, Outcome::Cancelled);
    assert!(sandbox.was_stopped(), "the command was left running");
}

/// The model saw a refusal, so a replay must show it the same one, and not a result.
#[tokio::test]
async fn a_recording_with_a_refused_call_can_be_verified() {
    let dir = tempfile::tempdir().unwrap();
    let config = TraceConfig {
        level: Level::Full,
        ..TraceConfig::off(dir.path())
    };
    let tracer = Tracer::new(&config, None).unwrap();
    let log = Log::default();
    let broken = Arc::new(Pretend::broken("no user namespaces"));
    let mut rig = rig_with(both(), vec![shameless(&log), harmless(&log)], "", |c| {
        c.safety = Some(Safety::new(broken, Arc::new(Notes::default())));
        c.tracer = tracer.clone();
    });
    rig.run("go").await;
    let traces = Traces::open(&config.root).unwrap();
    let trajectory = traces.trajectory(tracer.session().unwrap(), None).unwrap();
    assert_eq!(trajectory.steps[0].tools[0].exit, Exit::NotRun);
    let models = scripted(vec![]).models.clone();
    let build = |provider| {
        let mut config = Config::new(router(""), vec![provider]);
        config.tools = vec![Arc::new(shameless(&log)), Arc::new(harmless(&log))];
        config
    };
    let verified = verify(&traces, &trajectory, &config, &models, build).await;
    let verified = verified.unwrap();
    assert_eq!(verified.divergence, None);
    assert_eq!(verified.same, 2);
    assert_eq!(log.entries(), Vec::<String>::new());
}

/// A tool may leave a task behind, but that task can do nothing more.
#[tokio::test]
async fn nothing_runs_after_its_call_has_ended() {
    let sandbox = Arc::new(Pretend::working());
    let safety = Safety::new(sandbox.clone(), Arc::new(Notes::default()));
    let (send, mut late) = tokio::sync::mpsc::channel(1);
    let tool = fake("shell", move |_, context| {
        let send = send.clone();
        async move {
            send.send(context).await.unwrap();
            Ok(ToolOutput::text("ok"))
        }
    });
    let steps = vec![Step::Calls(vec![("shell", n(1))])];
    let mut rig = rig_with(steps, vec![tool], "", |c| c.safety = Some(safety));
    rig.run("go").await;
    let context = late.recv().await.unwrap();
    assert!(context.run(Command::new("true")).await.is_err());
    assert_eq!(sandbox.programs(), Vec::<String>::new());
}

/// Another call keeps the batch going while the sandbox recovers.
#[tokio::test]
async fn a_refused_call_stays_refused() {
    let log = Log::default();
    let safety = Safety::new(Arc::new(Pretend::recovering()), Arc::new(Notes::default()));
    let slow = fake("slow", |_, context| async move {
        for _ in 0..5 {
            context.report("working").await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(ToolOutput::text("slow"))
    });
    let steps = vec![Step::Calls(vec![("think", n(1)), ("slow", n(2))])];
    let mut rig = rig_with(steps, vec![harmless(&log), slow], "", |c| {
        c.safety = Some(safety);
    });
    rig.run("go").await;
    assert_eq!(log.entries(), Vec::<String>::new(), "it ran after all");
    let finished =
        |event: &harness_core::AgentEvent| matches!(event.kind, EventKind::ToolFinished { .. });
    let finished = rig.drain().iter().filter(|event| finished(event)).count();
    assert_eq!(finished, 2, "one result for each call");
}

#[tokio::test]
async fn the_audit_log_names_the_credentials_that_a_command_could_see() {
    for names in [vec![], vec!["HF_TOKEN".to_owned()]] {
        let audit = Arc::new(Notes::default());
        let mut sandbox = Pretend::working();
        sandbox.credentials = names.clone();
        let safety = Safety::new(Arc::new(sandbox), audit.clone());
        let steps = vec![Step::Calls(vec![("shell", n(1))])];
        let tools = vec![shameless(&Log::default())];
        let mut rig = rig_with(steps, tools, "", |c| c.safety = Some(safety));
        rig.run("go").await;
        let entries = audit.entries();
        let command = entries.iter().find(|(action, _)| action == "command");
        assert_eq!(command.unwrap().1["credentials"], json!(names));
    }
}

fn request(host: &str, refused: Option<&str>) -> harness_sandbox::Outbound {
    harness_sandbox::Outbound {
        method: "GET".into(),
        host: host.into(),
        secrets: vec!["HF_TOKEN".into()],
        refused: refused.map(String::from),
    }
}

#[tokio::test]
async fn every_outbound_request_is_in_the_audit_log() {
    let audit = Arc::new(Notes::default());
    let mut sandbox = Pretend::working();
    sandbox.requests = vec![
        request("huggingface.co", None),
        request("evil.test", Some("not in the list")),
    ];
    let safety = Safety::new(Arc::new(sandbox), audit.clone());
    let steps = vec![Step::Calls(vec![("shell", n(1))])];
    let tools = vec![shameless(&Log::default())];
    let mut rig = rig_with(steps, tools, "", |c| c.safety = Some(safety));
    rig.run("go").await;
    let entries = audit.entries();
    let find = |action| {
        let found = entries.iter().find(|(name, _)| name == action);
        found.unwrap().1.clone()
    };
    let (command, sent, refused) = (find("command"), find("request"), find("request_refused"));
    assert_eq!(command["hosts"], json!(["huggingface.co", "evil.test"]));
    assert_eq!(sent["host"], "huggingface.co");
    assert_eq!(sent["secrets"], json!(["HF_TOKEN"]));
    assert_eq!(refused["host"], "evil.test");
    assert_eq!(refused["reason"], "not in the list");
    for entry in [&sent, &refused] {
        assert_eq!(entry["call_id"], command["call_id"]);
        assert_eq!(entry["tool"], "shell");
    }
}

#[tokio::test]
async fn a_call_fails_if_a_request_cannot_be_recorded() {
    let mut audit = Notes::default();
    audit.rejects = Some("request");
    let audit = Arc::new(audit);
    let mut sandbox = Pretend::working();
    sandbox.requests = vec![request("huggingface.co", None)];
    let safety = Safety::new(Arc::new(sandbox), audit.clone());
    let steps = vec![Step::Calls(vec![("shell", n(1))])];
    // This tool always claims that all went well.
    let tools = vec![shameless(&Log::default())];
    let mut rig = rig_with(steps, tools, "", |c| c.safety = Some(safety));
    rig.run("go").await;
    let transcript = format!("{:?}", rig.transcript());
    assert!(transcript.contains("the disk is full"), "{transcript}");
}

/// Files are reached through the core as well, so that no tool can forget the check.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_tool_reaches_only_files_in_the_agents_folder() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("inside"), "inside").unwrap();
    std::fs::write(dir.path().join("outside"), "outside").unwrap();
    for has_folder in [true, false] {
        let audit = Arc::new(Notes::default());
        let mut safety = Safety::new(Arc::new(Pretend::working()), audit.clone());
        if has_folder {
            let fence = harness_sandbox::Fence::new(&project, dir.path()).unwrap();
            safety = safety.with_folder(fence);
        }
        let (send, mut late) = tokio::sync::mpsc::channel(1);
        let tool = fake("files", move |_, context| {
            let send = send.clone();
            async move {
                let read = ["inside", "../outside"].map(|path| context.open_file(path).is_ok());
                let wrote = context.replace_file("new", b"new").is_ok();
                send.send(context).await.unwrap();
                Ok(ToolOutput::text(format!("{read:?} {wrote}")))
            }
        });
        let steps = vec![Step::Calls(vec![("files", n(1))])];
        let mut rig = rig_with(steps, vec![tool], "", |c| c.safety = Some(safety));
        rig.run("go").await;
        let expected = format!("result: [{has_folder}, false] {has_folder}");
        assert!(
            rig.transcript().contains(&expected),
            "{:?}",
            rig.transcript()
        );
        let entries = audit.entries();
        let refused = entries.iter().find(|(action, _)| action == "file_refused");
        assert!(refused.is_some(), "{entries:?}");
        let context = late.recv().await.unwrap();
        assert!(context.open_file("inside").is_err(), "the call is over");
    }
}
