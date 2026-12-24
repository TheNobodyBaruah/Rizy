use crate::{
    AgentEvent, Archive, CancellationToken, Compactor, ContextView, EventKind, Files, Handle,
    Hooks, Identity, Ledger, Moment, NoHooks, Outcome, QueueMode, Safety, SessionLog, Spend,
    TurnDecision, TurnReport,
    archive::Asked,
    batch::{Call, Toolbox},
    event::Emitter,
    recording::{ending, name, unrecorded},
    request::{Answer, Client, Job, estimate_all, tokens},
    safety::{Gate, Refusals},
    session::{Record, Replay, Setup, without_reasoning},
};
use harness_ai::{Completion, Content, Message, Provider, Role, StopReason};
use harness_ext::Tool;
use harness_route::{Ask, DataClass, Pin, Router};
use harness_store::StoreError;
use harness_trace::{self as trace, Begin, Happened, Level, Tracer};
use harness_types::Id;
use std::{sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// What an agent is made of. The system prompt and tools stay the same for its whole life, since
/// changing them would invalidate prompt caches and signed reasoning.
pub struct Config {
    /// Which agent this is.
    pub identity: Identity,
    /// Chooses the model for each turn.
    pub router: Arc<Router>,
    /// Where the models are.
    pub providers: Vec<Arc<dyn Provider>>,
    /// What the model can call.
    pub tools: Vec<Arc<dyn Tool>>,
    /// What keeps the tools from doing harm. Without it, every tool call fails.
    pub safety: Option<Safety>,
    /// System prompt.
    pub system: Option<String>,
    /// The kind of work; the policy's fallback stage if absent.
    pub stage: Option<String>,
    /// The agent's role in a team.
    pub role: Option<String>,
    /// How sensitive the session's data is. A stored session keeps its class if that is higher.
    pub data_class: Option<DataClass>,
    /// How queued messages are delivered.
    pub queue_mode: QueueMode,
    /// Bounds on each run.
    pub limits: Limits,
    /// Where spending is counted. Give a subagent [`Ledger::for_child`] of its parent's.
    pub ledger: Arc<Ledger>,
    /// The host's callbacks.
    pub hooks: Arc<dyn Hooks>,
    /// Shortens long conversations.
    pub compactor: Option<Arc<dyn Compactor>>,
    /// Records what tools make. Without it, calls that make something fail.
    pub archive: Option<Archive>,
    /// Records what the agent does, for later judgement. Off unless the user wants it. Give a
    /// subagent [`Tracer::child`] of its parent's.
    pub tracer: Tracer,
}

impl Config {
    /// An agent without tools, with default limits and the router's budgets.
    #[must_use]
    pub fn new(router: Arc<Router>, providers: Vec<Arc<dyn Provider>>) -> Self {
        Self {
            identity: Identity::root(),
            ledger: Ledger::for_policy(&router),
            router,
            providers,
            tools: Vec::new(),
            safety: None,
            system: None,
            stage: None,
            role: None,
            data_class: None,
            queue_mode: QueueMode::default(),
            limits: Limits::default(),
            hooks: Arc::new(NoHooks),
            compactor: None,
            archive: None,
            tracer: Tracer::off(),
        }
    }
}

/// Bounds on each run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Model answers per run.
    pub max_turns: u32,
    /// Tokens per answer.
    pub max_output_tokens: u32,
    /// How often a request is repeated when the provider is busy or unreachable.
    pub retries: u32,
    /// How long tools and providers get to clean up after a cancellation.
    pub grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_turns: 100,
            max_output_tokens: 16_384,
            retries: 3,
            grace: Duration::from_secs(5),
        }
    }
}

/// Choices for one run.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// The model for the first turn only.
    pub pin: Option<Pin>,
    /// Cancels the run, its tools and any agents they started.
    pub cancel: CancellationToken,
}

/// How a run went.
#[derive(Clone, Debug, PartialEq)]
pub struct RunReport {
    /// How it ended.
    pub outcome: Outcome,
    /// What has been spent from this agent's budget, by it and by any agent that shares it.
    pub spend: Spend,
}

/// Why an agent could not be set up.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SetupError {
    /// Two tools have the same name.
    #[error("two tools are named {0:?}")]
    DuplicateTool(String),
    /// A tool's argument schema is not a valid JSON Schema.
    #[error("the schema of tool {tool:?} is invalid: {reason}")]
    InvalidSchema {
        /// The tool.
        tool: String,
        /// What is wrong.
        reason: String,
    },
    /// The session file could not be written.
    #[error("the session could not be saved: {0}")]
    Session(String),
}

/// One conversation and what is needed to continue it.
pub struct Agent {
    config: Config,
    tools: Toolbox,
    events: mpsc::Sender<AgentEvent>,
    handle: Handle,
    history: Vec<Message>,
    /// What is sent to models: the history, or a compacted form of it.
    context: Vec<Message>,
    /// A provider's count of tokens, and how many messages of the context it covers.
    measured: Option<(u64, usize)>,
    /// What the tools have read and changed.
    files: Files,
    client: Client,
    /// Tools are running, or were when the last run was dropped.
    in_batch: bool,
}

/// How a turn that worked ended.
enum Turn {
    /// The model is waiting for an answer to its tool results.
    Unfinished,
    /// The model or its tools consider the job complete.
    Complete,
    /// The model stopped for a reason that ends the run unless someone has more to say.
    Short(Outcome),
}

impl Agent {
    /// Sets up an agent that reports to `events`. The channel's capacity is how far it can get
    /// ahead of a slow reader.
    ///
    /// # Errors
    /// Returns [`SetupError`] if the tools are unusable.
    pub fn new(mut config: Config, events: mpsc::Sender<AgentEvent>) -> Result<Self, SetupError> {
        let Identity { agent, depth } = config.identity;
        let role = config.role.clone();
        config.tracer.set_agent(trace::Agent {
            id: agent,
            role,
            depth,
        });
        Ok(Self {
            tools: Toolbox::new(
                std::mem::take(&mut config.tools),
                config.archive.take(),
                Gate::new(config.safety.take(), format!("agent {agent}")),
            )?,
            client: Client::new(&config),
            config,
            events,
            handle: Handle::default(),
            history: Vec::new(),
            context: Vec::new(),
            measured: None,
            files: Files::default(),
            in_batch: false,
        })
    }

    /// Sets up an agent that continues the conversation in `log` and stores everything in it
    /// before acting on it. The session's model comes from the file as well. Messages that are
    /// queued but not delivered are not stored.
    ///
    /// # Errors
    /// Returns [`SetupError`] if the tools are unusable or the file cannot be written.
    pub fn with_session(
        config: Config,
        mut log: SessionLog,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<Self, SetupError> {
        let mut agent = Self::new(config, events)?;
        let failed = |error: StoreError| SetupError::Session(error.to_string());
        let (stored, class) = (log.replay(), agent.config.data_class);
        if class > stored.class {
            log.reclassify(class, "raised by the configuration")
                .map_err(failed)?;
        }
        let (system, tools) = (agent.config.system.clone(), agent.tools.specs.clone());
        let setup = Setup { system, tools };
        if stored.setup.as_ref() != Some(&setup) {
            log.append(Record::Setup(setup)).map_err(failed)?;
        }
        let replay = log.replay();
        agent.config.data_class = replay.class;
        if agent.config.tracer.level() > Level::Off {
            // Before anything else is recorded, so that it is known where that belongs.
            log.begin_branch().map_err(failed)?;
        }
        let tracer = &agent.config.tracer;
        tracer.resume(log.id(), &log.branch(), log.last_step());
        agent.handle = Handle::for_session(log, replay.pin.clone());
        agent.adopt(replay);
        Ok(agent)
    }

    /// Queues messages and sets the session's model, also during a run.
    #[must_use]
    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    /// The whole conversation. Every tool call in it is followed by its result.
    #[must_use]
    pub fn history(&self) -> &[Message] {
        &self.history
    }

    /// Works until there is nothing left to do, starting with `prompt` or with whatever is
    /// unanswered or queued. To stop early, cancel the token in `options`. Dropping the future
    /// also stops everything, but without cleaning up or settling.
    pub async fn run(&mut self, prompt: Option<Message>, options: RunOptions) -> RunReport {
        let (identity, grace) = (self.config.identity, self.config.limits.grace);
        let mut out = Emitter::new(self.events.clone(), identity, options.cancel.clone(), grace);
        self.handle.set_running(true);
        let outcome = self.drive(prompt, options, &mut out).await;
        self.handle.set_running(false);
        let spend = self.config.ledger.spend();
        let settled = EventKind::Settled {
            outcome: outcome.clone(),
            spend: spend.clone(),
        };
        out.emit(settled).await;
        RunReport { outcome, spend }
    }

    async fn drive(
        &mut self,
        prompt: Option<Message>,
        options: RunOptions,
        out: &mut Emitter,
    ) -> Outcome {
        let RunOptions { mut pin, cancel } = options;
        if let Err(outcome) = self.begin(prompt, &cancel, out).await {
            return outcome;
        }
        let mut pending = self
            .history
            .last()
            .is_some_and(|last| last.role == Role::User);
        let mut turn = 0;
        loop {
            if cancel.is_cancelled() {
                return Outcome::Cancelled;
            }
            if turn == self.config.limits.max_turns {
                let done = !pending && self.handle.try_idle();
                return if done {
                    Outcome::Done
                } else {
                    Outcome::TurnLimit
                };
            }
            let steering = self.handle.take_steering(self.config.queue_mode);
            pending |= !steering.is_empty();
            if let Err(outcome) = self.commit(steering, out).await {
                return outcome;
            }
            if !pending {
                let follow_ups = self.handle.take_follow_ups(self.config.queue_mode);
                if !follow_ups.is_empty() {
                    if let Err(outcome) = self.commit(follow_ups, out).await {
                        return outcome;
                    }
                } else if self.handle.try_idle() {
                    return Outcome::Done;
                } else {
                    continue; // something was queued just now
                }
            }
            turn += 1;
            let result = self.turn(turn, pin.take(), &cancel, out).await;
            pending = match self.end_turn(turn, result, &cancel, out).await {
                Ok(pending) => pending,
                Err(outcome) => return outcome,
            };
        }
    }

    async fn begin(
        &mut self,
        prompt: Option<Message>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<(), Outcome> {
        if std::mem::take(&mut self.in_batch) {
            // The last run was dropped while tools ran, and the file knows more about that.
            let repaired = self
                .handle
                .with_log(|log| log.repair(true).map(|()| log.replay()));
            if let Some(replay) = repaired {
                self.adopt(replay.map_err(|error| unsaved(&error))?);
            }
        }
        if let Some(prompt) = prompt {
            if !self.context.is_empty() {
                self.compact(Moment::BeforePrompt, cancel, out).await?;
            }
            self.commit(vec![prompt], out).await?;
        }
        Ok(())
    }

    /// Consults the compactor and the host. Returns whether the model has something to answer.
    async fn end_turn(
        &mut self,
        turn: u32,
        result: Result<Turn, Outcome>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<bool, Outcome> {
        if cancel.is_cancelled() {
            return Err(Outcome::Cancelled);
        }
        if result.is_ok() {
            self.compact(Moment::AfterTurn, cancel, out).await?;
        }
        let report = TurnReport {
            turn,
            messages: &self.history,
            error: result.as_ref().err(),
        };
        let decision = tokio::select! {
            decision = self.config.hooks.on_turn_end(&report) => decision,
            () = cancel.cancelled() => return Err(Outcome::Cancelled),
        };
        let ended = result?;
        match decision {
            TurnDecision::Stop => return Err(Outcome::Stopped),
            TurnDecision::Continue(text) => {
                self.commit(vec![text.as_str().into()], out).await?;
                return Ok(true);
            }
            TurnDecision::Neutral => {}
        }
        match ended {
            Turn::Unfinished => Ok(true),
            Turn::Complete => Ok(false),
            Turn::Short(_) if self.handle.has_steering() => Ok(false),
            Turn::Short(outcome) => Err(outcome),
        }
    }

    /// One answer from a model, and the tools it asks for. If recording is on, nothing is sent
    /// that could not be recorded, and a step that could not be recorded ends the run.
    async fn turn(
        &mut self,
        turn: u32,
        pin: Option<Pin>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Turn, Outcome> {
        let step = Id::generate();
        let tracer = self.config.tracer.clone();
        let branch = match tracer.level() {
            Level::Off => None,
            _ => self.handle.with_log(|log| log.branch()),
        };
        let begin = Begin {
            step,
            turn,
            data_class: self.config.data_class,
            branch: branch.as_deref(),
        };
        tracer.begin(begin).map_err(|error| unrecorded(&error))?;
        let result = self.answer_turn(turn, step, pin, cancel, out).await;
        if let Err(Outcome::Failed { reason }) = &result {
            tracer.error(reason);
        }
        // The conversation is whole by now, whatever happens to the record.
        let recorded = tracer.finish(ending(&result));
        let ended = result?;
        recorded.map_err(|error| unrecorded(&error))?;
        Ok(ended)
    }

    async fn answer_turn(
        &mut self,
        turn: u32,
        step: Id,
        pin: Option<Pin>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Turn, Outcome> {
        out.emit(EventKind::TurnStarted { turn, step }).await;
        let answer = match self.ask(pin.clone(), cancel, out).await {
            Err(Outcome::ContextOverflow) => {
                if !self.compact(Moment::Overflow, cancel, out).await? {
                    return Err(Outcome::ContextOverflow);
                }
                self.ask(pin, cancel, out).await?
            }
            asked => asked?,
        };
        let Answer {
            model,
            completion,
            tokens,
        } = answer;
        let Completion {
            content,
            stop_reason,
            abort_reason,
            ..
        } = completion;
        let calls: Vec<_> = content.iter().filter_map(call).collect();
        let message = Message {
            role: Role::Assistant,
            model: Some(model),
            content,
        };
        if !message.content.is_empty() {
            // Stored before any tool runs, so a crash cannot hide what was asked of them.
            self.store(|| Record::Message {
                message: message.clone(),
                tokens,
                step: Some(step),
                imported: false,
            })?;
            if !calls.is_empty() {
                return self
                    .use_tools(message, tokens, step, calls, cancel, out)
                    .await;
            }
            self.answer(message.clone(), tokens);
            out.emit(EventKind::Message(message)).await;
        }
        match stop_reason {
            StopReason::EndTurn | StopReason::ToolUse => Ok(Turn::Complete),
            StopReason::MaxTokens => Ok(Turn::Short(Outcome::OutputLimit)),
            StopReason::Refusal => Ok(Turn::Short(Outcome::Declined)),
            StopReason::Aborted if cancel.is_cancelled() => Err(Outcome::Cancelled),
            StopReason::Aborted => {
                let reason = abort_reason.unwrap_or_else(|| "the answer broke off".into());
                Err(Outcome::Failed { reason })
            }
        }
    }

    async fn use_tools(
        &mut self,
        answer: Message,
        tokens: Option<u64>,
        step: Id,
        calls: Vec<Call>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Turn, Outcome> {
        self.in_batch = true;
        out.emit(EventKind::Message(answer.clone())).await;
        let grace = self.config.limits.grace;
        let Some(model) = &answer.model else {
            return Err(Outcome::Failed {
                reason: "the answer names no model".into(),
            });
        };
        let data_class = self.config.data_class;
        let asked = Asked {
            model,
            step,
            data_class,
        };
        let records = (&self.handle, &self.config.tracer);
        let batch = self
            .tools
            .run(calls, asked, cancel, grace, records, out)
            .await;
        self.in_batch = false;
        // The answer joins the history together with its results, so calls are never unanswered.
        // The results are in the file already, one by one.
        self.answer(answer, tokens);
        self.files.add(batch.files);
        let results = Message::user(batch.results);
        self.append(results.clone());
        out.emit(EventKind::Message(results)).await;
        match batch.fault {
            Some(reason) => Err(Outcome::Failed { reason }),
            None if batch.finished => Ok(Turn::Complete),
            None => Ok(Turn::Unfinished),
        }
    }

    fn answer(&mut self, message: Message, tokens: Option<u64>) {
        self.append(message);
        if let Some(tokens) = tokens {
            self.measured = Some((tokens, self.context.len()));
        }
    }

    /// Sends the conversation to a model of the router's choice.
    async fn ask(
        &self,
        pin: Option<Pin>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Answer, Outcome> {
        let job = Job {
            ask: Ask {
                stage: self.config.stage.clone(),
                data_class: self.config.data_class,
                per_call: pin,
                session: self.handle.session_pin(),
                role: self.config.role.clone(),
                ..Ask::default()
            },
            system: self.config.system.as_deref(),
            messages: &self.context,
            tools: &self.tools.specs,
            tokens: self.size(),
            max_output_tokens: self.config.limits.max_output_tokens,
            can_shorten: self.config.compactor.is_some(),
            tracer: &self.config.tracer,
        };
        self.client.ask(job, cancel, out).await
    }

    /// Tokens in the next request: what the provider counted, and an estimate for what came
    /// after that.
    fn size(&self) -> u64 {
        if let Some((counted, messages)) = self.measured {
            return counted + estimate_all(&self.context[messages..]);
        }
        let system = self.config.system.as_ref().map_or(0, String::len);
        let tools = self.tools.specs.iter().map(|tool| {
            tool.name.len() + tool.description.len() + tool.input_schema.to_string().len()
        });
        estimate_all(&self.context) + tokens(system + tools.sum::<usize>())
    }

    /// Returns whether the conversation was shortened.
    async fn compact(
        &mut self,
        moment: Moment,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<bool, Outcome> {
        let Some(compactor) = &self.config.compactor else {
            return Ok(false);
        };
        let mut answers = self.history.iter().rev();
        let model = answers.find_map(|message| message.model.as_ref());
        let session_pin = self.handle.session_pin();
        let tracer = self.config.tracer.beside();
        let view = ContextView {
            messages: &self.context,
            tokens: self.size(),
            window: model.and_then(|model| self.client.window(model)),
            files: &self.files,
            data_class: self.config.data_class,
            session_pin: session_pin.as_ref(),
            tracer: &tracer,
        };
        let shorter = tokio::select! {
            shorter = compactor.compact(moment, &view) => shorter,
            () = cancel.cancelled() => {
                // Whatever it was doing has been dropped.
                let recorded = tracer.finish(trace::Outcome::Cancelled);
                recorded.map_err(|error| unrecorded(&error))?;
                Ok(None)
            }
        };
        let context = match shorter {
            Ok(Some(shorter)) => without_reasoning(&shorter),
            Ok(None) => return Ok(false),
            Err(reason) => {
                self.config.tracer.happened(|| Happened::CompactionFailed {
                    moment: name(moment),
                });
                out.emit(EventKind::CompactionFailed { moment, reason })
                    .await;
                return Ok(false);
            }
        };
        let (before, after) = (self.context.len(), context.len());
        self.store(|| Record::Compacted {
            moment,
            context: context.clone(),
        })?;
        self.context = context;
        self.measured = None;
        self.config.tracer.happened(|| Happened::Compaction {
            moment: name(moment),
            before,
            after,
        });
        out.emit(EventKind::Compacted {
            moment,
            before,
            after,
        })
        .await;
        Ok(true)
    }

    /// Writes to the session file, if there is one. Nothing happens that could not be written.
    fn store(&self, record: impl FnOnce() -> Record) -> Result<(), Outcome> {
        self.handle.record(record).map_err(|error| unsaved(&error))
    }

    fn append(&mut self, message: Message) {
        self.context.push(message.clone());
        self.history.push(message);
    }

    /// Stores messages and adds them to the conversation, then announces them.
    async fn commit(&mut self, messages: Vec<Message>, out: &mut Emitter) -> Result<(), Outcome> {
        for message in &messages {
            self.store(|| Record::Message {
                message: message.clone(),
                tokens: None,
                step: None,
                imported: false,
            })?;
            self.append(message.clone());
            self.config.tracer.arrived(message);
        }
        for message in messages {
            out.emit(EventKind::Message(message)).await;
        }
        Ok(())
    }

    /// Starts from a recorded conversation.
    pub(crate) fn seed(&mut self, messages: Vec<Message>, measured: Option<(u64, usize)>) {
        self.history.clone_from(&messages);
        self.context = messages;
        self.measured = measured;
    }

    /// Lets the tools through without a sandbox, except for the calls in `refusals`. Only for tools
    /// that return what was recorded and do nothing.
    pub(crate) fn replay_tools(&mut self, refusals: Refusals) {
        self.tools.gate = Gate::Replay(refusals);
    }

    /// Sets the limit for the runs to come.
    pub(crate) fn limit_turns(&mut self, turns: u32) {
        self.config.limits.max_turns = turns;
    }

    /// Takes over the state of the session file.
    fn adopt(&mut self, replay: Replay) {
        self.history = replay.messages();
        self.context = replay.context;
        self.measured = replay.measured;
        self.files = replay.files;
    }
}

fn unsaved(error: &StoreError) -> Outcome {
    let reason = format!("the conversation could not be saved: {error}");
    Outcome::Failed { reason }
}

fn call(content: &Content) -> Option<Call> {
    match content {
        Content::ToolCall {
            id,
            name,
            arguments,
        } => Some(Call {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        }),
        _ => None,
    }
}
