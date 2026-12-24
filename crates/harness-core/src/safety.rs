//! Deciding whether a tool call may run, and connecting tools to the sandbox (FR-6.1).

use crate::{CancellationToken, batch::Call};
use harness_ext::{
    BoxFuture, Command, Ended, NoAccess, NotRun, ReachFiles, RunCommand, ToolOutput,
};
use harness_sandbox::{AuditLog, FenceError, Folder, Outbound, Recorder, Sandbox, Tier};
use harness_store::Database;
use serde_json::{Value, json};
use std::{
    fs::File,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::timeout;

/// How long a sandbox may take to show that it works.
const CHECK_LIMIT: Duration = Duration::from_secs(30);

/// Where a tool ran that is part of this program and started no other.
const IN_PROCESS: &str = "in_process";

/// What an agent needs before any of its tools may run.
#[derive(Clone)]
pub struct Safety {
    /// Checked before every call.
    sandbox: Arc<dyn Sandbox>,
    /// For commands that need another tier.
    others: Vec<Arc<dyn Sandbox>>,
    audit: Arc<dyn AuditLog>,
    folder: Option<Arc<dyn Folder>>,
}

impl Safety {
    /// Runs commands in `sandbox`, as long as they need no other tier, and writes every call to
    /// `audit`.
    pub fn new(sandbox: Arc<dyn Sandbox>, audit: Arc<dyn AuditLog>) -> Self {
        Self {
            sandbox,
            others: Vec::new(),
            audit,
            folder: None,
        }
    }

    /// Adds a sandbox for commands that need its tier. Without one, they do not run.
    #[must_use]
    pub fn with_sandbox(mut self, sandbox: Arc<dyn Sandbox>) -> Self {
        self.others.push(sandbox);
        self
    }

    /// The sandbox of exactly this tier.
    fn sandbox(&self, tier: Tier) -> Option<&Arc<dyn Sandbox>> {
        let mut all = std::iter::once(&self.sandbox).chain(&self.others);
        all.find(|sandbox| sandbox.tier() == tier)
    }

    /// Lets tools use the files in `folder`. Without this they can use none.
    #[must_use]
    pub fn with_folder(self, folder: impl Folder + 'static) -> Self {
        Self {
            folder: Some(Arc::new(folder)),
            ..self
        }
    }
}

/// The audit log in the database.
#[derive(Clone, Debug)]
pub struct StoredAudit(pub Arc<Database>);

impl AuditLog for StoredAudit {
    fn write(&self, actor: &str, action: &str, detail: &Value) -> Result<(), String> {
        let written = self.0.audit(actor, action, detail);
        written.map_err(|error| error.to_string())
    }
}

/// Says why a recorded call was refused, if the next one with this identifier was.
pub type Refusals = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Decides whether tool calls run.
pub enum Gate {
    /// None do, because there is no sandbox.
    Closed,
    /// Those that the sandbox is ready for.
    Open {
        safety: Safety,
        /// Who asks, for the audit log.
        actor: String,
    },
    /// The tools do nothing but repeat a recording.
    Replay(Refusals),
}

/// Why a call does not run.
pub enum Refused {
    /// The run was cancelled in the meantime.
    Cancelled,
    /// It would not be safe.
    Unsafe {
        /// For the model.
        reason: String,
        /// Set if the whole run has to end.
        fault: Option<String>,
    },
}

impl Refused {
    fn because(reason: &str) -> Self {
        Self::Unsafe {
            reason: format!("the tool was not run: {reason}"),
            fault: None,
        }
    }
}

impl Gate {
    pub fn new(safety: Option<Safety>, actor: String) -> Self {
        match safety {
            Some(safety) => Self::Open { safety, actor },
            None => Self::Closed,
        }
    }

    /// Checks the sandbox and writes the call to the audit log. Nothing of the call may happen
    /// before this returns a guard.
    pub async fn admit(
        &self,
        call: &Call,
        cancel: &CancellationToken,
    ) -> Result<Arc<Guard>, Refused> {
        let (safety, actor) = match self {
            Self::Closed => return Err(Refused::because("no sandbox is set up")),
            Self::Replay(refusals) => {
                return match refusals(&call.id) {
                    Some(reason) => Err(Refused::Unsafe {
                        reason,
                        fault: None,
                    }),
                    None => Ok(Arc::new(Guard::replaying(cancel))),
                };
            }
            Self::Open { safety, actor } => (safety, actor),
        };
        let checked = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Refused::Cancelled),
            checked = timeout(CHECK_LIMIT, safety.sandbox.check()) => checked,
        };
        let problem = match checked {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => Some("the sandbox did not answer".into()),
        };
        let audited = Audited {
            safety: safety.clone(),
            actor: actor.clone(),
            tool: call.name.clone(),
            call_id: call.id.clone(),
        };
        let tier = safety.sandbox.tier().as_str();
        if let Some(problem) = problem {
            // It does not run either way, so a full disk changes nothing here.
            let _ = audited.write("tool_refused", tier, &json!({ "reason": problem }));
            return Err(Refused::because(&problem));
        }
        if let Err(error) = audited.write("tool_started", tier, &json!({})) {
            return Err(Refused::Unsafe {
                reason: format!("the tool was not run: {error}"),
                fault: Some(error),
            });
        }
        Ok(Arc::new(Guard {
            audited: Some(Arc::new(audited)),
            cancel: cancel.child_token(),
            seen: Mutex::default(),
        }))
    }
}

/// A call as the audit log knows it.
struct Audited {
    safety: Safety,
    actor: String,
    tool: String,
    call_id: String,
}

impl Audited {
    fn write(&self, action: &str, tier: &str, more: &Value) -> Result<(), String> {
        let mut detail = json!({
            "tool": self.tool,
            "call_id": self.call_id,
            "sandbox_tier": tier,
        });
        if let (Some(detail), Some(more)) = (detail.as_object_mut(), more.as_object()) {
            detail.extend(more.clone());
        }
        let written = self.safety.audit.write(&self.actor, action, &detail);
        written.map_err(|error| format!("the audit log cannot be written: {error}"))
    }
}

impl Audited {
    /// Writes down what a program asks of the internet, before it is sent.
    fn request(&self, tier: Tier, request: &Outbound) -> Result<(), String> {
        let mut detail = json!({ "method": request.method, "host": request.host });
        let action = match &request.refused {
            Some(reason) => {
                detail["reason"] = json!(reason);
                "request_refused"
            }
            None => {
                detail["secrets"] = json!(request.secrets);
                "request"
            }
        };
        self.write(action, tier.as_str(), &detail)
    }
}

/// Watches over one call. All its commands go through here.
pub struct Guard {
    /// Absent while a recording is repeated.
    audited: Option<Arc<Audited>>,
    /// Cancelled with the run, and when the call ends.
    cancel: CancellationToken,
    seen: Mutex<Seen>,
}

#[derive(Default)]
struct Seen {
    /// The weakest sandbox that the call has used.
    used: Option<Tier>,
    /// The first reason why a command did not run.
    failed: Option<String>,
}

impl Guard {
    fn replaying(cancel: &CancellationToken) -> Self {
        Self {
            audited: None,
            cancel: cancel.child_token(),
            seen: Mutex::default(),
        }
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn failed(&self, reason: String) -> NotRun {
        self.seen().failed.get_or_insert_with(|| reason.clone());
        NotRun(reason)
    }

    async fn command(&self, command: Command) -> Result<Ended, NotRun> {
        let Some(audited) = &self.audited else {
            return Err(self.failed("nothing runs while a recording is repeated".into()));
        };
        let over = || NotRun("the call is over".into());
        if self.cancel.is_cancelled() {
            return Err(over());
        }
        let tier = Tier::of(&command);
        let Some(sandbox) = audited.safety.sandbox(tier) else {
            let reason = format!("the {tier} sandbox is not set up");
            // It does not run either way, so a full disk changes nothing here.
            let detail = json!({ "program": command.program, "reason": reason });
            let _ = audited.write("command_refused", tier.as_str(), &detail);
            return Err(self.failed(reason));
        };
        // The program only: arguments can hold what the user pasted.
        let program = json!({
            "program": command.program,
            "credentials": sandbox.credentials(),
            "hosts": sandbox.hosts(&command),
        });
        audited
            .write("command", tier.as_str(), &program)
            .map_err(|error| self.failed(error))?;
        {
            let used = &mut self.seen().used;
            *used = Some(used.map_or(tier, |before| before.min(tier)));
        }
        // The program hears of a request that could not be written down, but might not say so.
        let unwritten = Arc::new(Mutex::new(None));
        let record: Recorder = {
            let (audited, unwritten) = (Arc::clone(audited), Arc::clone(&unwritten));
            Arc::new(move |request| {
                audited.request(tier, request).inspect_err(|error| {
                    let mut unwritten = unwritten.lock().unwrap_or_else(PoisonError::into_inner);
                    unwritten.get_or_insert_with(|| error.clone());
                })
            })
        };
        let ended = tokio::select! {
            biased;
            // Dropping the other future stops the command.
            () = self.cancel.cancelled() => return Err(over()),
            ended = sandbox.run(command, record) => ended,
        };
        let unwritten = unwritten.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(error) = &*unwritten {
            return Err(self.failed(error.clone()));
        }
        ended.map_err(|error| self.failed(error.to_string()))
    }

    /// Does something with a file, unless the call is over.
    fn file<T>(
        &self,
        path: &str,
        work: impl FnOnce(&dyn Folder) -> Result<T, FenceError>,
    ) -> Result<T, NoAccess> {
        let Some(audited) = &self.audited else {
            let reason = "nothing is used while a recording is repeated";
            return Err(NoAccess(reason.into()));
        };
        if self.cancel.is_cancelled() {
            return Err(NoAccess("the call is over".into()));
        }
        let result = match &audited.safety.folder {
            Some(folder) => work(&**folder),
            None => Err(FenceError::Refused {
                path: path.into(),
                reason: "this agent has no folder".into(),
            }),
        };
        result.map_err(|error| {
            if let FenceError::Refused { path, reason } = &error {
                // Nothing happens either way, so a full disk changes nothing here.
                let detail = json!({ "path": path, "reason": reason });
                let _ = audited.write("file_refused", IN_PROCESS, &detail);
            }
            NoAccess(error.to_string())
        })
    }

    /// Ends the call. Returns what really became of it, whatever the tool says, and where it ran.
    pub fn close(
        &self,
        output: ToolOutput,
        fault: &mut Option<String>,
    ) -> (ToolOutput, Option<&'static str>) {
        // A task that the tool left behind can start nothing more.
        self.cancel.cancel();
        let Some(audited) = &self.audited else {
            return (output, None);
        };
        let (used, failed) = {
            let seen = self.seen();
            (seen.used, seen.failed.clone())
        };
        let tier = used.map_or(IN_PROCESS, Tier::as_str);
        let output = match failed {
            Some(reason) => ToolOutput::error(format!("a command failed in its sandbox: {reason}")),
            None => output,
        };
        let ending = json!({ "failed": output.is_error });
        if let Err(error) = audited.write("tool_finished", tier, &ending) {
            fault.get_or_insert_with(|| error.clone());
            return (ToolOutput::error(error), Some(tier));
        }
        (output, Some(tier))
    }
}

impl RunCommand for Guard {
    fn run(&self, command: Command) -> BoxFuture<'_, Result<Ended, NotRun>> {
        Box::pin(self.command(command))
    }
}

impl ReachFiles for Guard {
    fn open(&self, path: &str) -> Result<File, NoAccess> {
        self.file(path, |folder| folder.open(path))
    }

    fn replace(&self, path: &str, content: &[u8]) -> Result<(), NoAccess> {
        self.file(path, |folder| folder.replace(path, content))
    }
}
