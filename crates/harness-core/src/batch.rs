//! Running the tool calls of one answer (FR-1.3).

use crate::{CancellationToken, EventKind, SetupError, event::Emitter};
use harness_ai::{Content, ToolSpec};
use harness_ext::{Progress, Tool, ToolContext, ToolFault, ToolOutput};
use jsonschema::Validator;
use serde_json::Value;
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    task::{Id, JoinError, JoinSet},
    time::{Instant, sleep_until, timeout},
};

/// The agent's tools, with their schemas ready for checking.
pub struct Toolbox {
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
    /// A tool that turned out to be unusable.
    pub fault: Option<String>,
}

impl Toolbox {
    pub fn new(tools: Vec<Arc<dyn Tool>>) -> Result<Self, SetupError> {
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
        Ok(Self { entries, specs })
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
        cancel: &CancellationToken,
        grace: Duration,
        out: &mut Emitter,
    ) -> Batch {
        let mut outputs: Vec<Option<ToolOutput>> = calls.iter().map(|_| None).collect();
        let mut jobs = Vec::new();
        for (index, call) in calls.iter().enumerate() {
            match self.check(call) {
                Ok(tool) => jobs.push(Job::new(index, call, tool)),
                Err(problem) => {
                    finish(&mut outputs[index], call, ToolOutput::error(problem), out).await;
                }
            }
        }
        let (progress, mut reports) = mpsc::channel(16);
        let mut running = Running {
            tasks: JoinSet::new(),
            calls: HashMap::new(),
        };
        let (mut deadline, mut fault) = (None, None);
        while outputs.iter().any(Option::is_none) {
            for position in 0..jobs.len() {
                let job = &jobs[position];
                let blocked = || {
                    let mut earlier = jobs[..position].iter();
                    earlier.any(|other| outputs[other.index].is_none() && job.conflicts(other))
                };
                if job.started || cancel.is_cancelled() || blocked() {
                    continue;
                }
                let call = &calls[job.index];
                let (call_id, name) = (call.id.clone(), call.name.clone());
                out.emit(EventKind::ToolStarted { call_id, name }).await;
                running.start(job, call, cancel.child_token(), progress.clone());
                jobs[position].started = true;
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
                    let (index, output) = running.ended(ended, &calls, &mut fault);
                    if let Some(output) = output {
                        finish(&mut outputs[index], &calls[index], output, out).await;
                    }
                }
            }
        }
        for (index, call) in calls.iter().enumerate() {
            if outputs[index].is_none() {
                let started = jobs.iter().any(|job| job.index == index && job.started);
                let text = if started {
                    "the run was cancelled before this tool finished; its effects are unknown"
                } else {
                    "the run was cancelled before this tool started"
                };
                finish(&mut outputs[index], call, ToolOutput::error(text), out).await;
            }
        }
        let finished = outputs
            .iter()
            .flatten()
            .all(|output| output.finishes && !output.is_error);
        let results = calls.into_iter().zip(outputs.into_iter().flatten());
        let results = results.map(|(call, output)| Content::ToolResult {
            call_id: call.id,
            output: output.text,
            is_error: output.is_error,
        });
        Batch {
            results: results.collect(),
            finished,
            fault,
        }
    }
}

/// A call that passed its checks.
struct Job {
    index: usize,
    tool: Arc<dyn Tool>,
    exclusive: bool,
    resources: Vec<String>,
    started: bool,
}

impl Job {
    fn new(index: usize, call: &Call, tool: &Arc<dyn Tool>) -> Self {
        Self {
            index,
            exclusive: tool.is_exclusive(&call.arguments),
            resources: tool.resources(&call.arguments),
            tool: Arc::clone(tool),
            started: false,
        }
    }

    fn conflicts(&self, other: &Self) -> bool {
        self.exclusive
            || other.exclusive
            || self
                .resources
                .iter()
                .any(|resource| other.resources.contains(resource))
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
        cancel: CancellationToken,
        progress: mpsc::Sender<Progress>,
    ) {
        let context = ToolContext::new(call.id.clone(), cancel, progress);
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

async fn finish(slot: &mut Option<ToolOutput>, call: &Call, output: ToolOutput, out: &mut Emitter) {
    let (text, is_error) = (output.text.clone(), output.is_error);
    *slot = Some(output);
    out.emit(EventKind::ToolFinished {
        call_id: call.id.clone(),
        output: text,
        is_error,
    })
    .await;
}
