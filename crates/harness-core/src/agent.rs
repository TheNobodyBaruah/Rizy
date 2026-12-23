use crate::{
    AgentEvent, CancellationToken, Compactor, EventKind, Handle, Hooks, Identity, Ledger, Moment,
    NoHooks, Outcome, QueueMode, Spend, TurnDecision, TurnReport,
    batch::{Call, Toolbox},
    event::Emitter,
    ledger::cost,
};
use harness_ai::{
    Capability, Completion, Content, Message, ModelId, Provider, ProviderError, Request, Role,
    StopReason, Usage,
};
use harness_ext::Tool;
use harness_route::{Ask, DataClass, Need, Pin, Refusal, Router};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep, sleep_until},
};

/// The longest wait a provider can ask for before the run gives up instead.
const LONGEST_WAIT: Duration = Duration::from_secs(300);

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
    /// System prompt.
    pub system: Option<String>,
    /// The kind of work; the policy's fallback stage if absent.
    pub stage: Option<String>,
    /// The agent's role in a team.
    pub role: Option<String>,
    /// How sensitive the session's data is.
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
            system: None,
            stage: None,
            role: None,
            data_class: None,
            queue_mode: QueueMode::default(),
            limits: Limits::default(),
            hooks: Arc::new(NoHooks),
            compactor: None,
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
        Ok(Self {
            tools: Toolbox::new(std::mem::take(&mut config.tools))?,
            config,
            events,
            handle: Handle::default(),
            history: Vec::new(),
            context: Vec::new(),
        })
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
        if let Some(prompt) = prompt {
            if !self.context.is_empty() {
                self.compact(Moment::BeforePrompt, &cancel, out).await;
            }
            self.commit(vec![prompt], out).await;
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
            self.commit(steering, out).await;
            if !pending {
                let follow_ups = self.handle.take_follow_ups(self.config.queue_mode);
                if !follow_ups.is_empty() {
                    self.commit(follow_ups, out).await;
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
            self.compact(Moment::AfterTurn, cancel, out).await;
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
                self.commit(vec![text.as_str().into()], out).await;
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

    /// One answer from a model, and the tools it asks for.
    async fn turn(
        &mut self,
        turn: u32,
        pin: Option<Pin>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Turn, Outcome> {
        out.emit(EventKind::TurnStarted { turn }).await;
        let (model, completion) = match self.ask(pin.clone(), cancel, out).await {
            Err(Outcome::ContextOverflow) => {
                if !self.compact(Moment::Overflow, cancel, out).await {
                    return Err(Outcome::ContextOverflow);
                }
                self.ask(pin, cancel, out).await?
            }
            asked => asked?,
        };
        let Completion {
            content,
            stop_reason,
            abort_reason,
            ..
        } = completion;
        let calls: Vec<_> = content.iter().filter_map(call).collect();
        let answer = Message {
            role: Role::Assistant,
            model: Some(model),
            content,
        };
        if !calls.is_empty() {
            return self.use_tools(answer, calls, cancel, out).await;
        }
        if !answer.content.is_empty() {
            self.commit(vec![answer], out).await;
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
        calls: Vec<Call>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Turn, Outcome> {
        // Announced first, so a recorder knows of the calls even if the process dies.
        out.emit(EventKind::Message(answer.clone())).await;
        let batch = self
            .tools
            .run(calls, cancel, self.config.limits.grace, out)
            .await;
        // The answer joins the history together with its results, so calls are never unanswered.
        self.append(answer);
        self.commit(vec![Message::user(batch.results)], out).await;
        match batch.fault {
            Some(reason) => Err(Outcome::Failed { reason }),
            None if batch.finished => Ok(Turn::Complete),
            None => Ok(Turn::Unfinished),
        }
    }

    /// Chooses a model, sets its cost aside and sends the conversation.
    async fn ask(
        &self,
        pin: Option<Pin>,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<(ModelId, Completion), Outcome> {
        let input = self.estimate_input();
        let worst = Usage {
            input,
            output: self.config.limits.max_output_tokens.into(),
            ..Usage::default()
        };
        let length = Need::Context(u32::try_from(worst.input + worst.output).unwrap_or(u32::MAX));
        let models = || {
            self.config
                .providers
                .iter()
                .flat_map(|p| p.models().iter().map(move |m| (p, m)))
        };
        let spent = models()
            .filter(|(_, model)| self.config.ledger.is_spent(&model.id, cost(model, &worst)))
            .map(|(_, model)| model.id.clone())
            .collect();
        let mut ask = Ask {
            stage: self.config.stage.clone(),
            data_class: self.config.data_class,
            require: self.needs(length),
            per_call: pin,
            session: self.handle.session_pin(),
            role: self.config.role.clone(),
            producer: None,
            spent,
        };
        let decision = self.config.router.resolve(&ask);
        out.emit(EventKind::ModelResolved(Box::new(decision.clone())))
            .await;
        let chosen = match decision.outcome {
            Ok(choice) => choice.model,
            Err(refusal) => {
                // If only the length is in the way, a shorter conversation may still fit.
                ask.require.retain(|need| *need != length);
                let too_long = self.config.compactor.is_some()
                    && matches!(refusal, Refusal::Unmet { .. })
                    && self.config.router.resolve(&ask).outcome.is_ok();
                return Err(if too_long {
                    Outcome::ContextOverflow
                } else {
                    Outcome::Refused(refusal)
                });
            }
        };
        let Some((provider, model)) = models().find(|(_, model)| model.id == chosen) else {
            return Err(Outcome::Failed {
                reason: format!("no provider is set up for {chosen}"),
            });
        };
        let reservation = self
            .config
            .ledger
            .reserve(&chosen, &decision.stage, cost(model, &worst))
            .map_err(|limit| Outcome::BudgetSpent { limit })?;
        let request = Request {
            model: chosen.clone(),
            system: self.config.system.clone(),
            messages: self.context.clone(),
            tools: self.tools.specs.clone(),
            max_output_tokens: self.config.limits.max_output_tokens,
        };
        let Some(completion) = self.send(&**provider, &request, cancel, out).await? else {
            reservation.settle_in_full();
            return Err(Outcome::Cancelled);
        };
        let written = estimate(&completion.content);
        let mut usage = completion.usage.unwrap_or(Usage {
            input,
            output: written,
            ..Usage::default()
        });
        if completion.stop_reason == StopReason::Aborted {
            // It was still paid for, and the provider's count may stop short of the end.
            usage.output = usage.output.max(written);
        }
        reservation.settle(cost(model, &usage));
        Ok((chosen, completion))
    }

    /// Sends a request, repeating it while the provider is busy. `None` means that the run was
    /// cancelled and the provider did not stop in time.
    async fn send(
        &self,
        provider: &dyn Provider,
        request: &Request,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> Result<Option<Completion>, Outcome> {
        let mut attempt = 0;
        loop {
            if cancel.is_cancelled() {
                return Err(Outcome::Cancelled);
            }
            out.emit(EventKind::Requested {
                model: request.model.clone(),
            })
            .await;
            let answered = stream(provider, request, cancel, self.config.limits.grace, out).await;
            let error = match answered {
                None => return Ok(None),
                Some(Ok(completion)) => return Ok(Some(completion)),
                Some(Err(ProviderError::ContextOverflow(_))) => {
                    return Err(Outcome::ContextOverflow);
                }
                Some(Err(error)) => error,
            };
            let backoff = Duration::from_secs(1 << attempt.min(6));
            let wait = match &error {
                ProviderError::RateLimited { retry_after, .. } => retry_after.unwrap_or(backoff),
                ProviderError::Unreachable(_) => backoff,
                _ => Duration::MAX,
            };
            let reason = error.to_string();
            if attempt == self.config.limits.retries || wait > LONGEST_WAIT {
                return Err(Outcome::Failed { reason });
            }
            attempt += 1;
            out.emit(EventKind::Retrying { wait, reason }).await;
            tokio::select! {
                () = sleep(wait) => {}
                () = cancel.cancelled() => return Err(Outcome::Cancelled),
            }
        }
    }

    /// What the conversation demands of a model, whatever the policy adds.
    fn needs(&self, length: Need) -> Vec<Need> {
        let mut content = self.context.iter().flat_map(|message| &message.content);
        let images = content.any(|content| matches!(content, Content::Image { .. }));

        [
            (!self.tools.specs.is_empty()).then_some(Need::Capability(Capability::Tools)),
            images.then_some(Need::Capability(Capability::Vision)),
            Some(length),
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn estimate_input(&self) -> u64 {
        let fixed = self.config.system.as_ref().map_or(0, String::len)
            + self
                .tools
                .specs
                .iter()
                .map(|tool| {
                    tool.name.len() + tool.description.len() + tool.input_schema.to_string().len()
                })
                .sum::<usize>();
        let messages = self
            .context
            .iter()
            .map(|message| estimate(&message.content));
        messages.sum::<u64>() + tokens(fixed)
    }

    /// Returns whether the conversation was shortened.
    async fn compact(
        &mut self,
        moment: Moment,
        cancel: &CancellationToken,
        out: &mut Emitter,
    ) -> bool {
        let Some(compactor) = &self.config.compactor else {
            return false;
        };
        let shorter = tokio::select! {
            shorter = compactor.compact(moment, &self.context) => shorter,
            () = cancel.cancelled() => None,
        };
        let Some(shorter) = shorter else { return false };
        let (before, after) = (self.context.len(), shorter.len());
        self.context = shorter;
        out.emit(EventKind::Compacted {
            moment,
            before,
            after,
        })
        .await;
        true
    }

    fn append(&mut self, message: Message) {
        self.context.push(message.clone());
        self.history.push(message);
    }

    /// Adds messages to the conversation, then announces them.
    async fn commit(&mut self, messages: Vec<Message>, out: &mut Emitter) {
        for message in &messages {
            self.append(message.clone());
        }
        for message in messages {
            out.emit(EventKind::Message(message)).await;
        }
    }
}

/// Passes on one answer's events. On cancellation the provider is told by closing the channel, so
/// it can return what it has; `None` means it did not within the grace period.
async fn stream(
    provider: &dyn Provider,
    request: &Request,
    cancel: &CancellationToken,
    grace: Duration,
    out: &mut Emitter,
) -> Option<Result<Completion, ProviderError>> {
    let (sender, mut events) = mpsc::channel(64);
    let mut answer = provider.stream(request, sender);
    let mut deadline = None;
    let answer = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled(), if deadline.is_none() => {
                events.close();
                deadline = Some(Instant::now() + grace);
            }
            Some(event) = events.recv() => out.emit(EventKind::Model(event)).await,
            answer = &mut answer => break Some(answer),
            () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                break None;
            }
        }
    };
    while let Ok(event) = events.try_recv() {
        out.emit(EventKind::Model(event)).await;
    }
    answer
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

/// Bytes per token, times two. Current models average about 2.5 bytes of English per token, and
/// too high a count is safer than too low a one.
const HALF_BYTES_PER_TOKEN: usize = 5;

/// A rough token count. Real counts replace it with FR-4.3.
fn estimate(content: &[Content]) -> u64 {
    let bytes = content.iter().map(|content| match content {
        Content::Text { text } => text.len(),
        // Providers scale images down, so their size in bytes says little.
        Content::Image { .. } => 8000,
        Content::Reasoning { text, opaque } => text
            .len()
            .max(opaque.as_ref().map_or(0, |opaque| opaque.data.len())),
        Content::ToolCall {
            name, arguments, ..
        } => name.len() + arguments.to_string().len(),
        Content::ToolResult { output, .. } => output.len(),
    });
    tokens(bytes.sum())
}

fn tokens(bytes: usize) -> u64 {
    (bytes * 2).div_ceil(HALF_BYTES_PER_TOKEN) as u64
}
