//! The tools with which a model hands work to the compute fabric (FR-7.1).
//!
//! They only write jobs down and read what became of them, so a job can outlive the call, the agent
//! and this process. Whoever set up [`Jobs`] runs them.

use crate::Archive;
use harness_compute::{Ending, JobEnd, JobSpec, JobState, JobStatus, Jobs, Needs};
use harness_ext::{Artefact, BoxFuture, Decision, Tool, ToolContext, ToolFault, ToolOutput};
use harness_types::{ContentHash, DataClass, Id};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::time::{Instant, sleep};

/// The longest that a model can wait in one call.
const LONGEST_WAIT: u64 = 600;

/// How often to look while it waits.
const LOOK: Duration = Duration::from_millis(200);

/// The most chunks that a model can ask for. It has to read the names of all their outputs.
const MOST_CHUNKS: u32 = 200;

/// The longest that the work of one job may take in all, if a model asks for it.
const LONGEST_WORK: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Characters shown of the end of a log.
const TAIL: usize = 2000;

#[derive(Clone, Copy)]
enum Kind {
    Submit,
    Status,
    Result,
    Cancel,
}

/// Whether someone is there to answer questions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    /// Yes. A call that needs approval waits for the answer, however long that takes.
    Attended,
    /// No. The job waits, and the agent goes on.
    Unattended,
}

struct JobTool {
    presence: Presence,
    /// Decisions that this agent knows of. Each is recorded once.
    known: Arc<Mutex<HashSet<Id>>>,
    kind: Kind,
    jobs: Arc<Jobs>,
    archive: Archive,
}

/// Tools to submit jobs, to look at them, to collect their results and to cancel them. Programs that
/// a model submits always count as untrusted. If a job needs approval, the tools can only wait for it.
/// To give it takes an [`Approver`](harness_compute::Approver), which is for interfaces.
#[must_use]
pub fn job_tools(jobs: &Arc<Jobs>, archive: &Archive, presence: Presence) -> Vec<Arc<dyn Tool>> {
    let known = Arc::default();
    let kinds = [Kind::Submit, Kind::Status, Kind::Result, Kind::Cancel];
    let tool = |kind| JobTool {
        presence,
        known: Arc::clone(&known),
        kind,
        jobs: Arc::clone(jobs),
        archive: archive.clone(),
    };
    let tools = kinds.map(|kind| Arc::new(tool(kind)) as Arc<dyn Tool>);
    tools.into()
}

#[derive(Deserialize)]
struct Request {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    inputs: BTreeMap<String, String>,
    #[serde(default)]
    outputs: Vec<String>,
    cpus: u32,
    memory_mb: u64,
    minutes: u64,
    gpu: Option<String>,
    chunks: Option<u32>,
    why: String,
}

/// What the tools note in a job for themselves.
#[derive(Deserialize)]
struct About {
    /// Records of the inputs.
    parents: Vec<ContentHash>,
    why: String,
}

impl JobTool {
    async fn act(&self, arguments: Value, context: &ToolContext) -> Result<ToolOutput, String> {
        let class = context.data_class();
        let (id, result) = if let Kind::Submit = self.kind {
            let id = self.submit(arguments, class).await?;
            (id, self.submitted(id, context).await)
        } else {
            let (id, _) = self.find(&arguments, class)?;
            let result = match self.kind {
                Kind::Status => self.status(arguments, context).await,
                Kind::Result => self.result(&arguments, class),
                Kind::Submit | Kind::Cancel => self.cancel(&arguments, class),
            };
            (id, result)
        };
        let mut output = result.unwrap_or_else(ToolOutput::error);
        let decisions = self.jobs.decisions(id).map_err(|error| error.to_string())?;
        let mut known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        let new = decisions.into_iter().filter(|(id, _)| known.insert(*id));
        output.decisions = new
            .map(|(_, granted)| Decision {
                action: "run_job",
                granted,
            })
            .collect();
        Ok(output)
    }

    /// Tells what became of a new job, and waits for the user if that is necessary and possible.
    async fn submitted(&self, id: Id, context: &ToolContext) -> Result<ToolOutput, String> {
        let state = || {
            let job = self.jobs.status(id);
            job.map(|job| job.state).map_err(|error| error.to_string())
        };
        let next = "Use job_status to see how it is doing.";
        let JobState::NeedsApproval { question, .. } = state()? else {
            return Ok(ToolOutput::text(format!("Submitted as job {id}. {next}")));
        };
        let expense = question.expense;
        let held = format!(
            "Submitted as job {id}, but the user has to approve it first, because {expense}. It \
             waits until then. {next}"
        );
        if self.presence == Presence::Unattended {
            return Ok(ToolOutput::text(held));
        }
        let asks = format!("job {id} needs your approval, because {expense}");
        context.report(asks).await;
        while matches!(state()?, JobState::NeedsApproval { .. }) {
            tokio::select! {
                () = context.cancelled() => return Ok(ToolOutput::text(held)),
                () = sleep(LOOK) => {}
            }
        }
        let decisions = self.jobs.decisions(id).map_err(|error| error.to_string())?;
        match decisions.last() {
            Some((_, true)) => Ok(ToolOutput::text(format!(
                "Submitted as job {id}. The user has approved it. {next}"
            ))),
            Some((_, false)) => Err(format!("the user said no to job {id}, so it does not run")),
            None => Err(format!("job {id} was stopped before the user had decided")),
        }
    }

    async fn submit(&self, arguments: Value, class: Option<DataClass>) -> Result<Id, String> {
        let asked: Request = serde_json::from_value(arguments).map_err(|e| e.to_string())?;
        let needs = Needs {
            cpus: asked.cpus,
            memory: asked.memory_mb.saturating_mul(1 << 20),
            gpu: asked.gpu,
            time: Duration::from_secs(asked.minutes.saturating_mul(60)),
        };
        let mut spec = JobSpec::new(asked.program, needs);
        let mut parents = Vec::new();
        for (name, artefact) in asked.inputs {
            let id: ContentHash = artefact
                .parse()
                .map_err(|_| format!("the input {name:?} is not the identifier of an artefact"))?;
            let record = self.archive.manifest.get(id).map_err(|e| e.to_string())?;
            // The log and the results would tell this session what is in it.
            if !DataClass::may_see(class, record.data_class) {
                return Err(too_sensitive(
                    &format!("the input {name:?}"),
                    record.data_class,
                ));
            }
            spec.inputs.insert(name, record.content);
            parents.push(id);
        }
        spec.args = asked.args;
        spec.outputs = asked.outputs;
        spec.chunks = asked.chunks;
        // Waiting and interruptions take time too.
        let work = spec.needs.time.saturating_mul(asked.chunks.unwrap_or(1));
        if work > LONGEST_WORK {
            return Err("one job can take at most 30 days, counting all chunks".into());
        }
        spec.expires_after = spec.expires_after.max(work.saturating_mul(2));
        spec.untrusted = true;
        // No input is more sensitive than this.
        spec.data_class = class;
        spec.about = json!({ "parents": parents, "why": asked.why });
        self.jobs.submit(spec).await.map_err(|e| e.to_string())
    }

    /// Finds a job that this session may know about.
    fn find(&self, arguments: &Value, class: Option<DataClass>) -> Result<(Id, JobStatus), String> {
        let id = arguments["job"].as_str().unwrap_or_default();
        let id: Id = id
            .parse()
            .map_err(|_| "this is not the identifier of a job")?;
        let job = self.jobs.status(id).map_err(|error| error.to_string())?;
        if !DataClass::may_see(class, job.spec.data_class) {
            return Err(too_sensitive(
                &format!("the data of job {id}"),
                job.spec.data_class,
            ));
        }
        Ok((id, job))
    }

    async fn status(&self, arguments: Value, context: &ToolContext) -> Result<ToolOutput, String> {
        let wait = arguments["wait_seconds"].as_u64().unwrap_or(0);
        let until = Instant::now() + Duration::from_secs(wait.min(LONGEST_WAIT));
        let (id, job) = loop {
            let (id, job) = self.find(&arguments, context.data_class())?;
            if matches!(job.state, JobState::Ended(_)) || Instant::now() >= until {
                break (id, job);
            }
            tokio::select! {
                () = context.cancelled() => break (id, job),
                () = sleep(LOOK) => {}
            }
        };
        let chunks = job.spec.chunks;
        let state = match job.state {
            JobState::Waiting => "is waiting to be started".into(),
            JobState::NeedsApproval {
                question,
                finished_chunks,
            } => format!(
                "waits for the user's approval{}, because {}",
                finished(finished_chunks, chunks),
                question.expense
            ),
            JobState::Running {
                launches,
                finished_chunks,
            } => {
                let finished = finished(finished_chunks, chunks);
                match launches.saturating_sub(finished_chunks) {
                    0 | 1 => format!("is running{finished}"),
                    // Those of chunks that are finished do not matter any more.
                    _ => format!("is running{finished}, after {launches} starts"),
                }
            }
            JobState::Ended(end) => {
                format!("{}; it ran here: {}", described(&end, chunks), end.place)
            }
        };
        let log = self.tail(id)?;
        let log = match log.as_str() {
            "" => "It has written nothing yet.".into(),
            log => format!("The end of its log:\n{log}"),
        };
        let why = job.waits_because.map_or(String::new(), |why| {
            format!(" It does not get on at the moment, but it is tried again by itself: {why}.")
        });
        Ok(ToolOutput::text(format!("Job {id} {state}.{why} {log}")))
    }

    /// The last part of a log.
    fn tail(&self, id: Id) -> Result<String, String> {
        let mut kept = Vec::new();
        let mut from = 0;
        loop {
            let part = self.jobs.log(id, from).map_err(|error| error.to_string())?;
            if part.is_empty() {
                break;
            }
            from += part.len() as u64;
            kept.extend(part);
            // A character takes at most four bytes.
            let extra = kept.len().saturating_sub(TAIL * 4);
            kept.drain(..extra);
        }
        let text = String::from_utf8_lossy(&kept);
        let extra = text.chars().count().saturating_sub(TAIL);
        Ok(text.chars().skip(extra).collect())
    }

    fn result(&self, arguments: &Value, class: Option<DataClass>) -> Result<ToolOutput, String> {
        let (id, job) = self.find(arguments, class)?;
        let JobState::Ended(end) = job.state else {
            return Err(format!("job {id} has not ended yet"));
        };
        let described = described(&end, job.spec.chunks);
        if end.ending != Ending::Succeeded && end.outputs.is_empty() {
            return Err(format!("job {id} {described}"));
        }
        let about: About = serde_json::from_value(job.spec.about.clone())
            .map_err(|_| format!("job {id} was not submitted by a model"))?;
        let mut spec = serde_json::to_value(&job.spec).map_err(|error| error.to_string())?;
        if let Some(spec) = spec.as_object_mut() {
            spec.remove("about");
        }
        let names: Vec<_> = end.outputs.keys().map(String::as_str).collect();
        let text = format!(
            "Job {id} {described}. It ran here: {}. Its outputs, in this order: {}.",
            end.place,
            names.join(", ")
        );
        let mut output = ToolOutput::text(text);
        for (name, content) in &end.outputs {
            output = output.with_artefact(Artefact {
                content: *content,
                parents: about.parents.clone(),
                settings: json!({
                    "job": spec,
                    "output": name,
                    "backend": end.backend,
                    "place": end.place,
                }),
                why: about.why.clone(),
            });
        }
        Ok(output)
    }

    fn cancel(&self, arguments: &Value, class: Option<DataClass>) -> Result<ToolOutput, String> {
        let (id, _) = self.find(arguments, class)?;
        self.jobs.cancel(id).map_err(|error| error.to_string())?;
        Ok(ToolOutput::text(format!("Job {id} will be stopped.")))
    }
}

fn too_sensitive(what: &str, class: Option<DataClass>) -> String {
    match class {
        Some(class) => format!("{what} is {class}, which is more sensitive than this session"),
        None => format!("nobody has said how sensitive {what} is, so this session may not use it"),
    }
}

/// How many chunks are finished, if the job has any.
fn finished(finished: u32, chunks: Option<u32>) -> String {
    let text = |chunks| format!(", with {finished} of {chunks} chunks finished");
    chunks.map(text).unwrap_or_default()
}

fn described(end: &JobEnd, chunks: Option<u32>) -> String {
    let ending = match &end.ending {
        Ending::Succeeded => "succeeded".into(),
        Ending::Failed { reason } => format!("failed: {reason}"),
        Ending::TimedOut => "was stopped at its time limit".into(),
        Ending::NotApproved => "was not run any further, because the user said no".into(),
        Ending::Cancelled => "was cancelled".into(),
        Ending::Expired => "was given up, because it was not done in time".into(),
    };
    let ending = ending + &finished(end.finished_chunks, chunks);
    match &end.log_lost {
        Some(reason) => format!("{ending} (its log is not complete: {reason})"),
        None => ending,
    }
}

impl Tool for JobTool {
    fn name(&self) -> &'static str {
        match self.kind {
            Kind::Submit => "job_submit",
            Kind::Status => "job_status",
            Kind::Result => "job_result",
            Kind::Cancel => "job_cancel",
        }
    }

    fn description(&self) -> &'static str {
        match self.kind {
            Kind::Submit => {
                "Submits a program that needs long or much computing, and returns the identifier of \
                 the job at once. The program starts in a folder of its own, finds its inputs in \
                 in/ and must write its outputs to out/. Use relative paths. It has no network, and \
                 it may be started again from the beginning. Split work of more than a few minutes \
                 into chunks, so that an interruption costs little. A job that can cost money \
                 or take long has to be approved by the user, and waits until then."
            }
            Kind::Status => "Shows how a job is doing and the end of its log. It can wait for it.",
            Kind::Result => {
                "Returns the outputs of a job that succeeded, as artefacts. Of a job with chunks that \
                 did not succeed, it returns those of the finished chunks."
            }
            Kind::Cancel => "Stops a job.",
        }
    }

    fn version(&self) -> &'static str {
        "3"
    }

    fn input_schema(&self) -> Value {
        let job = json!({ "type": "string", "description": "The identifier of the job." });
        let mut properties = json!({ "job": job });
        let mut required = json!(["job"]);
        match self.kind {
            Kind::Submit => {
                let texts = json!({ "type": "array", "items": { "type": "string" } });
                let number = json!({ "type": "integer", "minimum": 1 });
                properties = json!({
                    "program": { "type": "string" },
                    "args": texts,
                    "inputs": {
                        "type": "object",
                        "description": "Identifiers of artefacts, by their file name in in/.",
                        "additionalProperties": { "type": "string" },
                    },
                    "outputs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "File names in out/ to keep.",
                    },
                    "cpus": number,
                    "memory_mb": number,
                    "minutes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "It is stopped after this time. With chunks, this counts \
                                        for each of them.",
                    },
                    "chunks": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MOST_CHUNKS,
                        "description": "Runs the program this many times, one after the other. \
                                        RIZY_CHUNK holds which one it is, from 1, and RIZY_CHUNKS \
                                        how many there are. Each must write its whole state to \
                                        out/checkpoint, and the next one finds it as \
                                        in/checkpoint, but no other earlier output. The outputs \
                                        are kept for each chunk.",
                    },
                    "gpu": {
                        "type": "string",
                        "description": "The kind of graphics card, only if it needs one.",
                    },
                    "why": { "type": "string", "description": "What the result is for." },
                });
                required = json!(["program", "cpus", "memory_mb", "minutes", "why"]);
            }
            Kind::Status => {
                properties["wait_seconds"] = json!({
                    "type": "integer",
                    "minimum": 0,
                    "maximum": LONGEST_WAIT,
                    "description": "How long to wait for its end.",
                });
            }
            Kind::Result | Kind::Cancel => {}
        }
        json!({
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }

    fn run(
        &self,
        arguments: Value,
        context: ToolContext,
    ) -> BoxFuture<'_, Result<ToolOutput, ToolFault>> {
        Box::pin(async move {
            let result = self.act(arguments, &context).await;
            Ok(result.unwrap_or_else(ToolOutput::error))
        })
    }
}
