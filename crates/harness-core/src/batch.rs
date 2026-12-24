//! Running the tool calls of one answer (FR-1.3).

use crate::{
    Archive, CancellationToken, EventKind, Files, Handle, SetupError,
    archive::{Asked, record},
    event::Emitter,
    safety::{Gate, Guard, Refused},
    session::Record,
};
use harness_ai::{Content, ToolSpec};
use harness_ext::{
    Decision, Progress, ReachFiles, RunCommand, Tool, ToolContext, ToolFault, ToolOutput,
};
use harness_trace::{ContentHash, ToolEnd, Tracer};
use harness_types::DataClass;
use jsonschema::Validator;
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::{Id, JoinError, JoinSet},
    time::{Instant, sleep_until, timeout},
};

/// The agent's tools, with their schemas ready for checking.
pub struct Toolbox {
    archive: Option<Archive>,
    /// Decides whether a call may run at all.
    pub gate: Gate,
    entries: Vec<Entry>,
    /// In the order they were configured, which stays the same for the whole conversation.
    pub specs: Vec<ToolSpec>,
}

struct Entry {
    name: String,
    tool: Arc<dyn Tool>,
    validator: Validator,
}

/// One tool call, as the model wrote it.
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// What became of a batch: exactly one result per call, in the order of the calls.
pub struct Batch {
    pub results: Vec<Content>,
    /// Whether every call succeeded and considers the job complete.
    pub finished: bool,
    /// What the calls that succeeded used.
    pub files: Files,
    /// Why the run cannot go on: a tool is unusable, or a result could not be stored.
    pub fault: Option<String>,
}

impl Toolbox {
    pub fn new(
        tools: Vec<Arc<dyn Tool>>,
        archive: Option<Archive>,
        gate: Gate,
    ) -> Result<Self, SetupError> {
        let (mut entries, mut specs) = (Vec::<Entry>::new(), Vec::new());
        for tool in tools {
            let name = tool.name().to_owned();
            if entries.iter().any(|entry| entry.name == name) {
                return Err(SetupError::DuplicateTool(name));
            }
            let input_schema = tool.input_schema();
            let validator = jsonschema::validator_for(&input_schema).map_err(|error| {
                SetupError::InvalidSchema {
                    tool: name.clone(),
                    reason: error.to_string(),
                }
            })?;
            let description = tool.description().into();
            specs.push(ToolSpec {
                name: name.clone(),
                description,
                input_schema,
            });
            entries.push(Entry {
                name,
                tool,
                validator,
            });
        }
        Ok(Self {
            archive,
            gate,
            entries,
            specs,
        })
    }

    /// Finds the tool and checks the arguments. The error is for the model.
    fn check(&self, call: &Call) -> Result<&Arc<dyn Tool>, String> {
        let Some(entry) = self.entries.iter().find(|entry| entry.name == call.name) else {
            let known: Vec<_> = self
                .entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect();
            return Err(format!(
                "there is no tool {:?}; the tools are: {}",
                call.name,
                known.join(", ")
            ));
        };
        let problems: Vec<_> = entry
            .validator
            .iter_errors(&call.arguments)
            .take(5)
            .map(|error| format!("{}: {error}", error.instance_path()))
            .collect();
        if problems.is_empty() {
            Ok(&entry.tool)
        } else if call.arguments.is_string() {
            Err("the arguments are not valid JSON; nothing was run".into())
        } else {
            Err(format!(
                "invalid arguments; nothing was run: {}",
                problems.join("; ")
            ))
        }
    }

    /// Runs `calls`. Calls that conflict keep their order; the others run at the same time.
    pub async fn run(
        &self,
        calls: Vec<Call>,
        asked: Asked<'_>,
        cancel: &CancellationToken,
        grace: Duration,
        (handle, tracer): (&Handle, &Tracer),
        out: &mut Emitter,
    ) -> Batch {
        // Also cancelled when the session cannot be stored any more: nothing may run then.
        let cancel = &cancel.child_token();
        let mut done = Done {
            files: Files::default(),
            fault: None,
            handle,
            tracer,
            stop: cancel,
        };
        let mut outputs: Vec<Option<ToolOutput>> = calls.iter().map(|_| None).collect();
        let mut jobs = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            match self.check(call) {
                Ok(tool) => jobs.push(Job::new(index, call, tool)),
                Err(problem) => {
                    let output = ToolOutput::error(problem);
                    done.finish(&mut outputs, index, call, output, Used::default(), out)
                        .await;
                }
            }
        }
        let (progress, mut reports) = mpsc::channel(16);
        let mut running = Running {
            tasks: JoinSet::new(),
            calls: HashMap::new(),
        };
        let mut deadline = None;
        while outputs.iter().any(Option::is_none) {
            for position in 0..jobs.len() {
                let job = &jobs[position];
                let blocked = || {
                    let mut earlier = jobs[..position].iter();
                    earlier.any(|other| outputs[other.index].is_none() && job.conflicts(other))
                };
                let is_done = outputs[job.index].is_some();
                if is_done || job.guard.is_some() || cancel.is_cancelled() || blocked() {
                    continue;
                }
                let index = job.index;
                let call = &calls[index];
                let guard = match self.gate.admit(call, cancel).await {
                    Ok(guard) => guard,
                    Err(Refused::Cancelled) => continue,
                    Err(Refused::Unsafe { reason, fault }) => {
                        if let Some(fault) = fault {
                            done.fault.get_or_insert(fault);
                        }
                        let output = ToolOutput::error(reason);
                        done.finish(&mut outputs, index, call, output, Used::default(), out)
                            .await;
                        continue;
                    }
                };
                // Stored before it starts, so that after a crash "never started" is certain.
                if !done.store(|| Record::Started { call: job.index }) {
                    break;
                }
                tracer.tool_started(job.index, &call.name);
                let (call_id, name) = (call.id.clone(), call.name.clone());
                out.emit(EventKind::ToolStarted { call_id, name }).await;
                running.start(
                    job,
                    call,
                    asked.data_class,
                    cancel,
                    &guard,
                    progress.clone(),
                );
                jobs[position].guard = Some(guard);
            }
            if running.tasks.is_empty() {
                break; // cancelled before the rest could start
            }
            tokio::select! {
                biased;
                // Cancellation comes first, or a tool that never stops reporting could hold it off.
                () = cancel.cancelled(), if deadline.is_none() => {
                    deadline = Some(Instant::now() + grace);
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    // Dropping a call's future releases what it holds. The wait is bounded in
                    // case a tool blocks its thread, which cannot be interrupted.
                    let _ = timeout(grace, running.tasks.shutdown()).await;
                    break;
                }
                Some(report) = reports.recv() => show(report, out).await,
                Some(ended) = running.tasks.join_next_with_id() => {
                    // Whatever the tool reported comes before its result.
                    for _ in 0..reports.len() {
                        let Ok(report) = reports.try_recv() else { break };
                        show(report, out).await;
                    }
                    let (index, output) = running.ended(ended, &calls, &mut done.fault);
                    if let Some(mut output) = output {
                        // Whatever becomes of the call, the user has decided this.
                        for Decision { action, granted } in std::mem::take(&mut output.decisions) {
                            tracer.decided(action, granted);
                        }
                        let job = jobs.iter().find(|job| job.index == index);
                        let (output, tier) = close(job, output, &mut done.fault);
                        let version = job.map_or("", |job| job.tool.version());
                        let tool = (calls[index].name.as_str(), version);
                        let mut read = Vec::new();
                        if tracer.is_recording() {
                            let made = output.artefacts.iter();
                            read.extend(made.flat_map(|made| made.parents.iter().copied()));
                        }
                        let (output, written) =
                            record(self.archive.as_ref(), tool, asked, output);
                        let files = job.filter(|_| !output.is_error).map(Job::files);
                        let files = files.unwrap_or_default();
                        let used = Used { files, read, written, tier };
                        done.finish(&mut outputs, index, &calls[index], output, used, out).await;
                    }
                }
            }
        }
        for (index, call) in calls.iter().enumerate() {
            if outputs[index].is_none() {
                let job = jobs.iter().find(|job| job.index == index);
                let started = job.is_some_and(|job| job.guard.is_some());
                let text = if started {
                    "the run was cancelled before this tool finished; its effects are unknown"
                } else {
                    "the run was cancelled before this tool started"
                };
                let (output, tier) = close(job, ToolOutput::error(text), &mut done.fault);
                let used = Used {
                    tier,
                    ..Used::default()
                };
                done.finish(&mut outputs, index, call, output, used, out)
                    .await;
            }
        }
        let finished = outputs
            .iter()
            .flatten()
            .all(|output| output.finishes && !output.is_error);
        let results = calls.into_iter().zip(outputs.into_iter().flatten());
        Batch {
            results: results
                .map(|(call, output)| result(&call, &output))
                .collect(),
            finished,
            files: done.files,
            fault: done.fault,
        }
    }
}

/// Lets the guard have the last word on a call, if it was ever let through.
fn close(
    job: Option<&Job>,
    output: ToolOutput,
    fault: &mut Option<String>,
) -> (ToolOutput, Option<&'static str>) {
    match job.and_then(|job| job.guard.as_ref()) {
        Some(guard) => guard.close(output, fault),
        None => (output, None),
    }
}

/// A call that passed its checks.
struct Job {
    index: usize,
    tool: Arc<dyn Tool>,
    exclusive: bool,
    resources: Vec<String>,
    reads: Vec<String>,
    /// Present once it has started.
    guard: Option<Arc<Guard>>,
}

impl Job {
    fn new(index: usize, call: &Call, tool: &Arc<dyn Tool>) -> Self {
        Self {
            index,
            exclusive: tool.is_exclusive(&call.arguments),
            resources: tool.resources(&call.arguments),
            reads: tool.reads(&call.arguments),
            tool: Arc::clone(tool),
            guard: None,
        }
    }

    /// Two calls that only read the same thing do not conflict.
    fn conflicts(&self, other: &Self) -> bool {
        let changes = |one: &Self, other: &Self| {
            let mut used = other.resources.iter().chain(&other.reads);
            used.any(|resource| one.resources.contains(resource))
        };
        self.exclusive || other.exclusive || changes(self, other) || changes(other, self)
    }

    fn files(&self) -> Files {
        let changed: BTreeSet<_> = self.resources.iter().cloned().collect();
        let read = self
            .reads
            .iter()
            .filter(|file| !changed.contains(*file))
            .cloned()
            .collect();
        Files { read, changed }
    }
}

type Ended = Result<ToolOutput, ToolFault>;

struct Running {
    tasks: JoinSet<Ended>,
    /// Which call each task runs, since a crashed task returns nothing else.
    calls: HashMap<Id, usize>,
}

impl Running {
    fn start(
        &mut self,
        job: &Job,
        call: &Call,
        class: Option<DataClass>,
        cancel: &CancellationToken,
        guard: &Arc<Guard>,
        progress: mpsc::Sender<Progress>,
    ) {
        let runner = Arc::clone(guard) as Arc<dyn RunCommand>;
        let files = Arc::clone(guard) as Arc<dyn ReachFiles>;
        let cancel = cancel.child_token();
        let context = ToolContext::new(call.id.clone(), cancel, progress, runner, files)
            .with_data_class(class);
        let (tool, arguments) = (Arc::clone(&job.tool), call.arguments.clone());
        let task = self
            .tasks
            .spawn(async move { tool.run(arguments, context).await });
        self.calls.insert(task.id(), job.index);
    }

    fn ended(
        &self,
        ended: Result<(Id, Ended), JoinError>,
        calls: &[Call],
        fault: &mut Option<String>,
    ) -> (usize, Option<ToolOutput>) {
        let id = ended.as_ref().map_or_else(JoinError::id, |(id, _)| *id);
        let index = self.calls[&id];
        let output = match ended {
            Ok((_, Ok(output))) => output,
            Ok((_, Err(ToolFault(reason)))) => {
                let reason = format!("the tool {} is unusable: {reason}", calls[index].name);
                fault.get_or_insert_with(|| reason.clone());
                ToolOutput::error(reason)
            }
            Err(error) => match error.try_into_panic() {
                Ok(panic) => {
                    let text = panic.downcast_ref::<&str>().map(ToString::to_string);
                    let text = text.or_else(|| panic.downcast_ref::<String>().cloned());
                    ToolOutput::error(format!("the tool crashed: {}", text.unwrap_or_default()))
                }
                Err(_) => return (index, None),
            },
        };
        (index, Some(output))
    }
}

async fn show(report: Progress, out: &mut Emitter) {
    let Progress { call_id, text } = report;
    out.emit(EventKind::ToolProgress { call_id, text }).await;
}

fn result(call: &Call, output: &ToolOutput) -> Content {
    Content::ToolResult {
        call_id: call.id.clone(),
        output: output.text.clone(),
        is_error: output.is_error,
    }
}

/// What a call used and made.
#[derive(Default)]
struct Used {
    files: Files,
    /// Provenance records.
    read: Vec<ContentHash>,
    /// Provenance records.
    written: Vec<ContentHash>,
    /// Where it ran.
    tier: Option<&'static str>,
}

/// Collects what comes out of a batch, storing it on the way.
struct Done<'a> {
    files: Files,
    fault: Option<String>,
    handle: &'a Handle,
    tracer: &'a Tracer,
    stop: &'a CancellationToken,
}

impl Done<'_> {
    /// Returns whether it worked. If not, the batch comes to an end.
    fn store(&mut self, record: impl FnOnce() -> Record) -> bool {
        let stored = self.handle.record(record);
        if let Err(error) = &stored {
            self.fault
                .get_or_insert_with(|| format!("the work could not be saved: {error}"));
            self.stop.cancel();
        }
        stored.is_ok()
    }

    async fn finish(
        &mut self,
        outputs: &mut [Option<ToolOutput>],
        index: usize,
        call: &Call,
        output: ToolOutput,
        used: Used,
        out: &mut Emitter,
    ) {
        let end = ToolEnd {
            output: &output.text,
            is_error: output.is_error,
            finishes: output.finishes,
            read: &used.read,
            written: &used.written,
            sandbox_tier: used.tier,
        };
        self.tracer.tool_finished(index, end);
        let files = used.files;
        let result = result(call, &output);
        let kept = files.clone();
        self.store(|| Record::Result {
            call: index,
            result,
            files: kept,
        });
        self.files.add(files);
        let event = EventKind::ToolFinished {
            call_id: call.id.clone(),
            output: output.text.clone(),
            is_error: output.is_error,
        };
        outputs[index] = Some(output);
        out.emit(event).await;
    }
}
