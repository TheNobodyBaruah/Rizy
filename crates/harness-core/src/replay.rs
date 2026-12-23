//! Running recorded steps again (FR-5.5).

use crate::{
    Agent, AgentEvent, CancellationToken, Config, Handle, NoHooks, Outcome, QueueMode, RunOptions,
    RunReport, SessionLog, SetupError, StoreError,
    session::{Record, Setup},
};
use harness_ai::{
    BoxFuture, Completion, Content, Event, Message, ModelDescriptor, ModelId, Provider,
    ProviderError, Request, StopReason,
};
use harness_ext::{Tool, ToolContext, ToolFault, ToolOutput};
use harness_route::Pin;
use harness_trace::{
    self as trace, Exit, Level, Mode, Step, TraceConfig, TraceError, Tracer, Traces, Trajectory,
    difference,
};
use harness_types::Id;
use serde_json::Value;
use std::{
    collections::{HashMap, VecDeque},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
};
use tokio::sync::mpsc;

/// Why a replay was not possible.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    /// The recording cannot be used in this way.
    #[error(transparent)]
    Trace(#[from] TraceError),
    /// The agent could not be set up.
    #[error(transparent)]
    Setup(#[from] SetupError),
    /// The new session could not be written.
    #[error(transparent)]
    Session(#[from] StoreError),
    /// The start of the conversation is not recorded.
    #[error("the recording does not begin with the conversation, so it cannot be run from there")]
    NoBeginning,
}

/// What [`verify`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    /// How many steps came out the same.
    pub same: usize,
    /// Steps that cannot be checked: they were cancelled or failed, which depends on timing and
    /// on the outside world, or the conversation before them is not known.
    pub skipped: Vec<Id>,
    /// The first step that came out differently.
    pub divergence: Option<Divergence>,
}

/// Where the harness behaves differently now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divergence {
    /// The recorded step.
    pub step: Id,
    /// What is different.
    pub what: String,
}

/// Runs the harness again on the recorded answers, and compares every step. Nothing is sent
/// anywhere: `build` gets a provider that plays the recording back, and must make the agent's
/// configuration, compactor included, from that one alone. `models` are the models it claims to
/// have. Tools do not run: their arguments are checked, and they return what was recorded.
///
/// `config` must redact what the recording did. The host's hooks are left out, because what they
/// said is part of the recording.
///
/// # Errors
/// Returns [`ReplayError`] if the recording cannot be read or the agent cannot be set up. A
/// difference is not an error.
pub async fn verify(
    traces: &Traces,
    trajectory: &Trajectory,
    config: &TraceConfig,
    models: &[ModelDescriptor],
    build: impl Fn(Arc<dyn Provider>) -> Config,
) -> Result<Verified, ReplayError> {
    let _hold = hold(traces, trajectory)?;
    let mut verified = Verified {
        same: 0,
        skipped: Vec::new(),
        divergence: None,
    };
    let mut steps = &trajectory.steps[..];
    // The last step with an answer that counted.
    let mut previous = None;
    while let Some(first) = steps.first() {
        let length = stretch(steps, trajectory);
        let before = match length {
            0 => None,
            _ => traces.conversation_before(first)?,
        };
        let Some(before) = before else {
            verified.skipped.push(first.step_id);
            steps = &steps[1..];
            continue;
        };
        let (now, later) = steps.split_at(length);
        let start = (before, previous.and_then(|step| measured(step, first)));
        let again = play(traces, now, start, config, models, &build).await?;
        verified.divergence = diverging(now, &again, &mut verified.same);
        if verified.divergence.is_some() {
            break;
        }
        previous = last_main(now);
        steps = later;
    }
    Ok(verified)
}

/// Keeps the recording from being deleted while it is read.
fn hold(traces: &Traces, trajectory: &Trajectory) -> Result<trace::Hold, ReplayError> {
    let last = trajectory.last().ok_or(ReplayError::NoBeginning)?;
    Ok(traces.hold(last.session_id)?)
}

/// The first of the steps that is different, and how. Counts those before it.
fn diverging(steps: &[Step], again: &[Step], same: &mut usize) -> Option<Divergence> {
    for (index, recorded) in steps.iter().enumerate() {
        let what = match again.get(index) {
            // The conversation was given to the first step as it was, shortened or not.
            Some(again) if index == 0 => {
                let mut recorded = recorded.clone();
                recorded.events.clone_from(&again.events);
                difference(&recorded, again)
            }
            Some(again) if (recorded.turn == 1) != (again.turn == 1) => {
                Some("which requests are made")
            }
            Some(again) => difference(recorded, again),
            None => Some("the work ends before this step"),
        };
        if let Some(what) = what {
            return Some(Divergence {
                step: recorded.step_id,
                what: what.into(),
            });
        }
        *same += 1;
    }
    let last = last_main(steps)?;
    let more = again[steps.len()..].iter().any(|step| step.turn > 0);
    (more && !expects_more(last)).then(|| Divergence {
        step: last.step_id,
        what: "another request follows this step".into(),
    })
}

/// Whether the model has yet to answer what its tools returned. If no answer was recorded,
/// something stopped the run.
fn expects_more(step: &Step) -> bool {
    let finished = |tool: &trace::ToolRun| tool.finishes && tool.exit == Exit::Ok;
    !step.tools.iter().all(finished)
}

fn last_main(steps: &[Step]) -> Option<&Step> {
    steps.iter().rev().find(|step| step.turn > 0)
}

/// How many steps from the first one on can be played back in one go.
fn stretch(steps: &[Step], trajectory: &Trajectory) -> usize {
    let mut main: Option<&Step> = None;
    let end = steps.iter().position(|step| {
        let is_main = step.turn > 0;
        let known = match step.result {
            trace::Outcome::Answered => true,
            // A failed summary is part of what happened.
            trace::Outcome::Failed | trace::Outcome::Refused => !is_main,
            trace::Outcome::Cancelled => false,
        };
        let follows = main.map_or(is_main, |main| {
            (!is_main || step.parent_step_id == Some(main.step_id))
                && step.data_class == main.data_class
                && step.branch == main.branch
                && !trajectory.broken_after.contains(&main.step_id)
        });
        if is_main {
            main = Some(step);
        }
        !(known && follows)
    });
    end.unwrap_or(steps.len())
}

/// What the provider had counted before a step, as the agent remembers it.
fn measured(previous: &Step, next: &Step) -> Option<(u64, usize)> {
    let aborted = previous.stop_reason == Some(StopReason::Aborted);
    let usage = previous.usage.filter(|_| !aborted)?;
    let (old, new) = (previous.content.as_ref()?, next.content.as_ref()?);
    let covered = old.messages.len() + 1;
    let tokens = usage.input + usage.output + usage.cache_read + usage.cache_write;
    let goes_on = new.messages.len() >= covered && new.messages.starts_with(&old.messages);
    (goes_on && tokens > 0).then_some((tokens, covered))
}

/// Plays a stretch of recorded steps back and returns the trace of that.
async fn play(
    traces: &Traces,
    steps: &[Step],
    (before, measured): (Vec<Message>, Option<(u64, usize)>),
    config: &TraceConfig,
    models: &[ModelDescriptor],
    build: impl Fn(Arc<dyn Provider>) -> Config,
) -> Result<Vec<Step>, ReplayError> {
    let Some(first) = steps.first() else {
        return Ok(Vec::new());
    };
    let (folder, scratch) = traces.scratch()?;
    let tracer = Tracer::new(
        &TraceConfig {
            root: folder.path().into(),
            level: Level::Full,
            ..config.clone()
        },
        None,
    )?;
    let results = Arc::<Mutex<Results>>::default();
    let player = Arc::new(Player {
        models: models.to_vec(),
        replies: Mutex::new(replies(traces, steps)?),
        results: Arc::clone(&results),
        handle: OnceLock::new(),
    });
    let mut built = build(Arc::clone(&player) as Arc<dyn Provider>);
    built.tracer = tracer.clone();
    built.hooks = Arc::new(NoHooks);
    built.queue_mode = QueueMode::All;
    built.archive = None;
    built.data_class = first.data_class;
    let tools = built.tools.into_iter().map(|tool| {
        let results = Arc::clone(&results);
        Arc::new(Recorded { tool, results }) as Arc<dyn Tool>
    });
    built.tools = tools.collect();
    // Nobody listens, which does not hold the agent up.
    let mut agent = Agent::new(built, mpsc::channel(1).0)?;
    agent.seed(before, measured);
    let refused = Arc::clone(&results);
    agent.replay_tools(Box::new(move |call| {
        let mut results = lock(&refused);
        let next = results.get_mut(call)?;
        next.pop_front_if(|(ran, _)| !*ran)
            .map(|(_, output)| output.text)
    }));
    let handle = player.handle.get_or_init(|| agent.handle());
    for (index, run) in runs(steps).iter().enumerate() {
        let (Some(first), Some(last)) = (run.first(), run.last()) else {
            continue;
        };
        // One more than recorded, to see whether the harness goes on where it had stopped.
        let more = usize::from(!expects_more(last));
        agent.limit_turns(u32::try_from(run.len() + more).unwrap_or(u32::MAX));
        let mut next = Next::new(traces, first)?;
        // The agent looks at a conversation before a prompt joins it. Before the first step of
        // all, that is part of what is given.
        let has_prompt = index > 0 && !next.arrived.is_empty();
        let prompt = has_prompt.then(|| next.arrived.remove(0));
        next.deliver(handle);
        agent.run(prompt, RunOptions::default()).await;
    }
    match scratch.trajectory(tracer.session().unwrap_or_else(Id::generate), None) {
        Ok(again) => Ok(again.steps),
        // Not one request was made.
        Err(TraceError::UnknownStep(_)) => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// The main agent's steps, run by run.
fn runs(steps: &[Step]) -> Vec<Vec<&Step>> {
    let mut runs: Vec<Vec<&Step>> = Vec::new();
    for step in steps.iter().filter(|step| step.turn > 0) {
        match runs.last_mut() {
            Some(run) if step.turn > 1 => run.push(step),
            _ => runs.push(vec![step]),
        }
    }
    runs
}

/// Every answer in the order in which the requests were made.
fn replies(traces: &Traces, steps: &[Step]) -> Result<VecDeque<Reply>, ReplayError> {
    let mut replies = VecDeque::new();
    // The answer of a step whose conversation was too long comes after the summary.
    let mut waiting: Option<Reply> = None;
    let mut mains = steps.iter().filter(|step| step.turn > 0).skip(1);
    for step in steps {
        if step.turn == 0 {
            let answer = traces.answer(step)?;
            let answered = step.result == trace::Outcome::Answered;
            let answer = answer.filter(|_| answered).ok_or("it failed as recorded");
            replies.push_back(Reply::new(
                answer.map_err(|text| ProviderError::Malformed(text.into())),
            ));
            replies.extend(waiting.take());
            continue;
        }
        replies.extend(waiting.take());
        let answer = traces.answer(step)?;
        let answer = answer.ok_or(TraceError::NoContent(step.step_id))?;
        let calls: Vec<_> = answer.content.iter().filter_map(call_id).collect();
        let mut results = Results::new();
        let outputs = calls.into_iter().zip(traces.tool_results(step)?);
        for ((id, text), tool) in outputs.zip(&step.tools) {
            let mut output = ToolOutput::text(text.unwrap_or_default());
            (output.is_error, output.finishes) = (tool.exit != Exit::Ok, tool.finishes);
            let ran = tool.exit != Exit::NotRun;
            results.entry(id).or_default().push_back((ran, output));
        }
        // What starts a new run waits until this one has ended.
        let next = mains.next().filter(|next| next.turn > 1);
        let next = next.map(|next| Next::new(traces, next));
        let reply = Reply {
            results,
            next: next.transpose()?,
            ..Reply::new(Ok(answer))
        };
        if step.overflowed() {
            let too_long = ProviderError::ContextOverflow("as recorded".into());
            replies.push_back(Reply::new(Err(too_long)));
        }
        if step.overflowed() || step.was_shortened() {
            waiting = Some(reply);
        } else {
            replies.push_back(reply);
        }
    }
    replies.extend(waiting);
    Ok(replies)
}

fn call_id(content: &Content) -> Option<String> {
    match content {
        Content::ToolCall { id, .. } => Some(id.clone()),
        _ => None,
    }
}

/// Recorded results by the identifier of their call, which can repeat, and whether the tool ran.
type Results = HashMap<String, VecDeque<(bool, ToolOutput)>>;

struct Reply {
    answer: Result<Completion, ProviderError>,
    results: Results,
    next: Option<Next>,
}

impl Reply {
    fn new(answer: Result<Completion, ProviderError>) -> Self {
        Self {
            answer,
            results: Results::new(),
            next: None,
        }
    }
}

/// What the user's side did before a step.
struct Next {
    arrived: Vec<Message>,
    /// The model that the user had chosen.
    pin: Option<Pin>,
}

impl Next {
    fn new(traces: &Traces, step: &Step) -> Result<Self, TraceError> {
        let content = step.content.as_ref();
        let content = content.ok_or(TraceError::NoContent(step.step_id))?;
        let by_user = |scope: &str| matches!(scope, "per_call" | "session");
        let resolution = step.resolution.as_ref();
        let chosen = resolution.filter(|r| r.winning_scope.as_deref().is_some_and(by_user));
        let model = chosen.and_then(|resolution| resolution.model.as_ref());
        Ok(Self {
            arrived: traces.messages(&content.arrived)?,
            pin: model.and_then(|model| model.parse().ok()).map(Pin::Exact),
        })
    }

    fn deliver(self, handle: &Handle) {
        // Without a session file there is nothing that could fail.
        let _ = handle.set_session_pin(self.pin);
        for message in self.arrived {
            handle.steer(message);
        }
    }
}

/// Plays recorded answers back.
struct Player {
    models: Vec<ModelDescriptor>,
    replies: Mutex<VecDeque<Reply>>,
    results: Arc<Mutex<Results>>,
    handle: OnceLock<Handle>,
}

impl Player {
    fn reply(&self) -> Result<Completion, ProviderError> {
        let reply = lock(&self.replies).pop_front();
        let over = || ProviderError::Malformed("the recording ends here".into());
        let reply = reply.ok_or_else(over)?;
        if !reply.results.is_empty() {
            *lock(&self.results) = reply.results;
        }
        // The agent takes this in after the turn.
        if let (Some(next), Some(handle)) = (reply.next, self.handle.get()) {
            next.deliver(handle);
        }
        reply.answer
    }
}

impl Provider for Player {
    fn models(&self) -> &[ModelDescriptor] {
        &self.models
    }

    fn stream<'a>(
        &'a self,
        _: &'a Request,
        _: mpsc::Sender<Event>,
    ) -> BoxFuture<'a, Result<Completion, ProviderError>> {
        Box::pin(async { self.reply() })
    }
}

/// A tool that returns what was recorded instead of doing anything.
struct Recorded {
    tool: Arc<dyn Tool>,
    results: Arc<Mutex<Results>>,
}

impl Tool for Recorded {
    fn name(&self) -> &str {
        self.tool.name()
    }

    fn description(&self) -> &str {
        self.tool.description()
    }

    fn version(&self) -> &str {
        self.tool.version()
    }

    fn input_schema(&self) -> Value {
        self.tool.input_schema()
    }

    fn is_exclusive(&self, arguments: &Value) -> bool {
        self.tool.is_exclusive(arguments)
    }

    fn resources(&self, arguments: &Value) -> Vec<String> {
        self.tool.resources(arguments)
    }

    fn reads(&self, arguments: &Value) -> Vec<String> {
        self.tool.reads(arguments)
    }

    fn run(&self, _: Value, context: ToolContext) -> BoxFuture<'_, Result<ToolOutput, ToolFault>> {
        let mut results = lock(&self.results);
        let next = results.get_mut(context.call_id());
        let next = next.and_then(VecDeque::pop_front);
        let next = next.map(|(_, output)| output);
        let next = next.unwrap_or_else(|| ToolOutput::error("no result was recorded"));
        Box::pin(async { Ok(next) })
    }
}

/// How a [`rerun`] went.
#[derive(Clone, Debug, PartialEq)]
pub struct Rerun {
    /// Its session in the trace. Every step names the recording and the model that answered then.
    pub session: Id,
    /// One report for each time that the user had said something.
    pub reports: Vec<RunReport>,
}

/// Gives the recorded prompts to a live model, `model`, in a new conversation. Tools really run,
/// since another model calls them differently. What the user had said while the agent worked is
/// said once it is done. The data is treated as at least as sensitive as the recorded session
/// ever was. This ends early if a run fails, is cancelled or is refused.
///
/// # Errors
/// Returns [`ReplayError`] if the recording cannot be used, recording is off in `trace`, or the
/// agent cannot be set up.
pub async fn rerun(
    traces: &Traces,
    trajectory: &Trajectory,
    trace: &TraceConfig,
    mut config: Config,
    model: ModelId,
    cancel: CancellationToken,
    events: mpsc::Sender<AgentEvent>,
) -> Result<Rerun, ReplayError> {
    if trace.level == Level::Off {
        return Err(TraceError::Off.into());
    }
    let _hold = hold(traces, trajectory)?;
    let first = trajectory.steps.first().ok_or(ReplayError::NoBeginning)?;
    let before = traces.conversation_before(first)?;
    if before.is_none_or(|before| !before.is_empty()) {
        return Err(ReplayError::NoBeginning);
    }
    let origin = trajectory.origin(Mode::Rerun);
    config.tracer = Tracer::for_replay(trace, origin.ok_or(ReplayError::NoBeginning)?)?;
    config.queue_mode = QueueMode::All;
    config.data_class = config.data_class.max(trajectory.data_class);
    let session = config.tracer.session().unwrap_or_else(Id::generate);
    let mut agent = Agent::new(config, events)?;
    let handle = agent.handle();
    handle.set_session_pin(Some(Pin::Exact(model)))?;
    let mut reports = Vec::new();
    for step in trajectory.steps.iter().filter(|step| step.turn > 0) {
        let arrived = Next::new(traces, step)?.arrived;
        if arrived.is_empty() {
            continue;
        }
        for message in arrived {
            handle.steer(message);
        }
        let cancel = cancel.clone();
        let report = agent.run(None, RunOptions { pin: None, cancel }).await;
        let is_over = matches!(
            report.outcome,
            Outcome::Cancelled
                | Outcome::Failed { .. }
                | Outcome::Refused(_)
                | Outcome::BudgetSpent { .. }
                | Outcome::ContextOverflow
        );
        reports.push(report);
        if is_over {
            break;
        }
    }
    Ok(Rerun { session, reports })
}

/// Starts a new session file with the conversation as it was after the last step of
/// `trajectory`. Continue it with [`Agent::with_session`], and give that agent
/// [`Tracer::for_replay`] of [`Trajectory::origin`], so that its trace says where it comes from.
/// The file says so in any case.
///
/// With a `model`, the session keeps that model's reasoning and stays with it. Without one, the
/// reasoning is left out and any model can go on.
///
/// # Errors
/// Returns [`TraceError::ForeignSignature`] if another model signed reasoning in the
/// conversation, or another error if the recording cannot be read or the file cannot be written.
pub fn fork(
    traces: &Traces,
    trajectory: &Trajectory,
    path: &Path,
    model: Option<&ModelId>,
) -> Result<SessionLog, ReplayError> {
    let last = trajectory.last().ok_or(ReplayError::NoBeginning)?;
    let _hold = hold(traces, trajectory)?;
    let messages = traces.conversation_after(last, model)?;
    let (system, tools) = traces.setup(last)?;
    let mut log = SessionLog::create(path)?;
    let (session, step) = (last.session_id, last.step_id);
    let origin = format!("continues session {session} after step {step}");
    log.reclassify(trajectory.data_class, &origin)?;
    // Before the messages, since reasoning is signed together with it.
    log.append(Record::Setup(Setup { system, tools }))?;
    if let Some(model) = model {
        let model = Some(Pin::Exact(model.clone()));
        log.append(Record::Pin { model })?;
    }
    for message in messages {
        log.import(message)?;
    }
    log.repair(false)?;
    Ok(log)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
