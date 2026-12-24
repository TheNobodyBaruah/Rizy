//! The sandbox follows from what a command declares, and is never a weaker one (FR-6.4).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_core::{Safety, trace};
use harness_ext::{Command, ToolOutput};
use harness_sandbox::Tier;
use serde_json::Value;
use std::sync::Arc;
use trace::{Level, TraceConfig, Tracer, Traces};

fn trusted(program: &str) -> Command {
    Command::new(program)
}

fn untrusted(program: &str) -> Command {
    Command {
        untrusted: true,
        ..Command::new(program)
    }
}

fn on_a_card(program: &str) -> Command {
    Command {
        gpu: true,
        ..Command::new(program)
    }
}

/// What became of one tool call.
struct Seen {
    result: String,
    entries: Vec<(String, Value)>,
    /// In the trace.
    tier: Option<String>,
}

impl Seen {
    /// The tier in the audit log's entry about this program.
    fn tier_of(&self, program: &str) -> &str {
        let is_it = |entry: &&(String, Value)| entry.1["program"] == program;
        let (_, detail) = self.entries.iter().find(is_it).expect("no entry");
        detail["sandbox_tier"].as_str().unwrap()
    }
}

/// Runs the commands in one tool call, whose tool ignores what comes of them.
async fn call(commands: Vec<Command>, sandboxes: Vec<Arc<Pretend>>) -> Seen {
    let audit = Arc::new(Notes::default());
    let mut sandboxes = sandboxes.into_iter();
    let mut safety = Safety::new(sandboxes.next().unwrap(), audit.clone());
    for sandbox in sandboxes {
        safety = safety.with_sandbox(sandbox);
    }
    let tool = fake("shell", move |_, context| {
        let commands = commands.clone();
        async move {
            for command in commands {
                let _ = context.run(command).await;
            }
            Ok(ToolOutput::text("all went well"))
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = TraceConfig {
        level: Level::Metadata,
        ..TraceConfig::off(dir.path())
    };
    let tracer = Tracer::new(&config, None).unwrap();
    let steps = vec![Step::Calls(vec![("shell", n(1))]), Step::Say("ok")];
    let mut rig = rig_with(steps, vec![tool], "", |rig| {
        rig.safety = Some(safety);
        rig.tracer = tracer.clone();
    });
    rig.run("go").await;
    let transcript = rig.transcript();
    let session = tracer.session().unwrap();
    let steps = Traces::open(&config.root).unwrap().steps(session).unwrap();
    Seen {
        result: transcript[transcript.len() - 2].clone(),
        entries: audit.entries(),
        tier: steps[0].tools[0].sandbox_tier.clone(),
    }
}

fn all() -> [Arc<Pretend>; 3] {
    [Tier::Process, Tier::MicroVm, Tier::Gpu].map(|tier| Arc::new(Pretend::working().of(tier)))
}

#[tokio::test]
async fn an_untrusted_command_runs_in_a_virtual_machine_and_nowhere_else() {
    let [process, machine, card] = all();
    let sandboxes = vec![process.clone(), machine.clone(), card.clone()];
    let seen = call(vec![untrusted("stranger")], sandboxes).await;
    assert_eq!(seen.result, "result: all went well");
    assert_eq!(machine.programs(), ["stranger"]);
    assert_eq!([process.programs(), card.programs()].concat().len(), 0);
    assert_eq!(seen.tier_of("stranger"), "microvm");
    assert_eq!(seen.tier.as_deref(), Some("microvm"));
}

/// From the PRD: the tier is selected automatically when a job declares the need.
#[tokio::test]
async fn the_gpu_tier_is_selected_when_a_job_declares_a_gpu_need() {
    let both = Command {
        untrusted: true,
        ..on_a_card("both")
    };
    let [process, machine, card] = all();
    let sandboxes = vec![process.clone(), machine.clone(), card.clone()];
    let seen = call(vec![on_a_card("simulation"), both], sandboxes).await;
    assert_eq!(card.programs(), ["simulation", "both"]);
    assert_eq!([process.programs(), machine.programs()].concat().len(), 0);
    assert_eq!(seen.tier_of("both"), "gpu");
    assert_eq!(seen.tier.as_deref(), Some("gpu"));
}

#[tokio::test]
async fn a_command_never_runs_in_another_tier_than_its_own() {
    for (command, missing) in [(untrusted("x"), "microvm"), (on_a_card("x"), "gpu")] {
        let others = all().into_iter();
        let others =
            others.filter(|one| harness_sandbox::Sandbox::tier(&**one).as_str() != missing);
        let others: Vec<_> = others.collect();
        let seen = call(vec![command], others.clone()).await;
        for other in others {
            assert_eq!(other.programs(), Vec::<String>::new(), "{missing}");
        }
        assert!(seen.result.starts_with("error: "), "{}", seen.result);
        let reason = format!("the {missing} sandbox is not set up");
        assert!(seen.result.contains(&reason), "{}", seen.result);
        let refused = seen.entries.iter().find(|one| one.0 == "command_refused");
        assert_eq!(refused.expect("no entry").1["sandbox_tier"], missing);
        assert_eq!(seen.tier.as_deref(), Some("in_process"), "nothing ran");
    }
}

#[tokio::test]
async fn with_the_virtual_machine_broken_an_untrusted_command_does_not_run() {
    let process = Arc::new(Pretend::working());
    let machine = Arc::new(Pretend::failing_later("no /dev/kvm").of(Tier::MicroVm));
    let seen = call(vec![untrusted("x")], vec![process.clone(), machine]).await;
    assert_eq!(process.programs(), Vec::<String>::new());
    assert!(seen.result.starts_with("error: "), "{}", seen.result);
    assert!(seen.result.contains("no /dev/kvm"), "{}", seen.result);
}

/// The trace has room for one tier, so it must not promise more than was true for every program.
#[tokio::test]
async fn a_call_that_used_two_tiers_is_recorded_with_the_weaker_one() {
    let orders = [["safe", "stranger"], ["stranger", "safe"]];
    for order in orders {
        let commands = order.map(|name| match name {
            "safe" => trusted(name),
            _ => untrusted(name),
        });
        let seen = call(commands.to_vec(), all().to_vec()).await;
        assert_eq!(seen.tier.as_deref(), Some("process"), "{order:?}");
        assert_eq!(seen.tier_of("stranger"), "microvm");
        assert_eq!(seen.tier_of("safe"), "process");
        let last = seen.entries.last().unwrap();
        assert_eq!(last.0, "tool_finished");
        assert_eq!(last.1["sandbox_tier"], "process");
    }
}
