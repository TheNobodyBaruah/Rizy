//! The agent with the real process sandbox (FR-6.1).
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_core::Safety;
use harness_ext::{Command, ToolOutput};
use harness_sandbox::ProcessSandbox;
use std::{path::Path, sync::Arc};

/// Offers a tool that uses the sandbox and one that does not, and notes which of them began.
async fn try_both(change: impl FnOnce(&mut ProcessSandbox)) -> (Vec<String>, Log, Arc<Notes>) {
    let mut sandbox = ProcessSandbox::new(Path::new("/nonexistent"));
    sandbox.cgroups = Some(false);
    change(&mut sandbox);
    let (log, audit) = (Log::default(), Arc::new(Notes::default()));
    let noted = log.clone();
    let shell = fake("shell", move |_, context| {
        noted.add("shell");
        async move {
            let ended = context.run(Command::new("whoami-in-sandbox")).await;
            Ok(ToolOutput::text(format!("{}", ended.is_ok())))
        }
    });
    let noted = log.clone();
    let think = fake("think", move |_, _| {
        noted.add("think");
        async { Ok(ToolOutput::text("thought")) }
    });
    let steps = vec![Step::Calls(vec![("shell", n(1)), ("think", n(2))])];
    let safety = Safety::new(Arc::new(sandbox), audit.clone());
    let mut rig = rig_with(steps, vec![shell, think], "", |c| c.safety = Some(safety));
    rig.run("go").await;
    (rig.transcript(), log, audit)
}

/// The exit criterion of the phase, with the real thing.
#[tokio::test]
async fn with_bubblewrap_broken_every_tool_call_fails() {
    for broken in ["/nonexistent/bwrap", "/usr/bin/false", "/usr/bin/true"] {
        let (transcript, log, audit) = try_both(|s| s.program = broken.into()).await;
        assert_eq!(log.entries(), Vec::<String>::new(), "{broken}: a tool ran");
        let errors = transcript.iter().filter(|line| line.starts_with("error: "));
        assert_eq!(errors.count(), 2, "{broken}: {transcript:?}");
        let refused = audit.entries();
        assert!(refused.iter().all(|(action, _)| action == "tool_refused"));
    }
}

/// The counterpart, so that the test above cannot pass because nothing ever runs. It needs a
/// working bubblewrap.
#[tokio::test]
async fn with_bubblewrap_working_tools_run() {
    let (transcript, log, audit) = try_both(|_| {}).await;
    assert_eq!(log.entries().len(), 2, "{transcript:?}");
    assert!(
        transcript.contains(&"result: true".into()),
        "{transcript:?}"
    );
    let entries = audit.entries();
    let command = entries.iter().find(|(action, _)| action == "command");
    assert_eq!(command.unwrap().1["sandbox_tier"], "process");
}
