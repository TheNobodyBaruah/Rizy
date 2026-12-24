use crate::{
    Agent, Approval, Artefacts, Block, Exit, Happened, Level, Note, Outcome, Params, Replayed,
    Resolution, SegmentWriter, Signature, Step, StepContent, Timing, Tokens, ToolRun, TraceConfig,
    TraceError, Traces,
    prune::shared_lock,
    scrub::Scrubber,
    write::{now_ms, schema},
};
use harness_ai::{Completion, Content, Message, Request};
use harness_store::{ContentHash, DataClass, Id, StoreError};
use serde::Serialize;
use std::{
    fs::File,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Instant,
};

/// Records what one agent does. Clones record the same agent; [`Self::child`] is for others.
/// While the level is [`Level::Off`], every method returns at once and no file exists.
///
/// The agent calls these methods itself, so nothing is lost when a reader of its events is slow.
/// Problems with writing are kept until [`Self::finish`] reports them.
#[derive(Clone, Debug, Default)]
pub struct Tracer(Option<Inner>);

#[derive(Clone, Debug)]
struct Inner {
    /// Whether another agent began the session.
    child: bool,
    shared: Arc<Shared>,
    state: Arc<Mutex<State>>,
}

/// What all agents of a session share.
#[derive(Debug)]
struct Shared {
    root: PathBuf,
    campaign: Option<String>,
    replayed: Option<Replayed>,
    scrubber: Scrubber,
    output: Mutex<Output>,
}

#[derive(Debug)]
struct Output {
    session: Id,
    level: Level,
    traces: Option<Traces>,
    writer: Option<Writer>,
}

/// A segment. A step ends in the one it began in, whatever the level is by then.
type Writer = Arc<Mutex<SegmentWriter>>;

/// One agent's.
#[derive(Debug, Default)]
struct State {
    agent: Option<Agent>,
    branch: Option<String>,
    last: Option<Id>,
    open: Option<Open>,
    /// What came since the last step, for the next one.
    arrived: Vec<Message>,
    notes: Vec<Happened>,
    /// The messages of the last step that was written, and its segment. They are usually the
    /// beginning of the next request, and pruning keeps them as long as the segment is in use.
    stored: Option<(Writer, Vec<(Message, ContentHash)>)>,
}

/// A step that has begun and not ended.
#[derive(Debug)]
struct Open {
    step: Step,
    traces: Traces,
    writer: Writer,
    began: Instant,
    /// When each tool call started.
    calls: Vec<Option<Instant>>,
    stored: Vec<(Message, ContentHash)>,
    problem: Option<TraceError>,
    /// Keeps old traces from being deleted while new ones may refer to their content.
    _lock: File,
}

/// What a new step is.
#[derive(Clone, Copy, Debug)]
pub struct Begin<'a> {
    /// Identifies it here, in the session and in provenance.
    pub step: Id,
    /// Which turn of its run it is, from 1; 0 for a request outside of any turn.
    pub turn: u32,
    /// How sensitive the session's data is.
    pub data_class: Option<DataClass>,
    /// The branch of the session: `main`, or the branch's first entry. If absent, the same as
    /// before.
    pub branch: Option<&'a str>,
}

/// The end of a tool call.
#[derive(Clone, Copy, Debug, Default)]
pub struct ToolEnd<'a> {
    /// The result.
    pub output: &'a str,
    /// Whether it failed.
    pub is_error: bool,
    /// Whether it declared the job complete.
    pub finishes: bool,
    /// Provenance records of what it used.
    pub read: &'a [ContentHash],
    /// Provenance records of what it made.
    pub written: &'a [ContentHash],
    /// Where it ran. Ignored if it did not run.
    pub sandbox_tier: Option<&'a str>,
}

impl Tracer {
    /// Never records anything.
    #[must_use]
    pub fn off() -> Self {
        Self(None)
    }

    /// Records a session at the configured level. If the agent has a stored session, the trace
    /// takes over its identifier.
    ///
    /// # Errors
    /// Returns [`TraceError`] if the names to redact cannot be used.
    pub fn new(config: &TraceConfig, campaign: Option<String>) -> Result<Self, TraceError> {
        Self::build(config, campaign, None)
    }

    /// Like [`Self::new`], for a replay of recorded steps.
    ///
    /// # Errors
    /// As [`Self::new`].
    pub fn for_replay(config: &TraceConfig, of: Replayed) -> Result<Self, TraceError> {
        Self::build(config, None, Some(of))
    }

    fn build(
        config: &TraceConfig,
        campaign: Option<String>,
        replayed: Option<Replayed>,
    ) -> Result<Self, TraceError> {
        let session = Id::generate();
        let output = Output {
            session,
            level: config.level,
            traces: None,
            writer: None,
        };
        let shared = Shared {
            root: config.root.clone(),
            campaign,
            replayed,
            scrubber: Scrubber::new(&config.redact)?,
            output: Mutex::new(output),
        };
        Ok(Self(Some(Inner {
            child: false,
            shared: Arc::new(shared),
            state: Arc::default(),
        })))
    }

    /// The session's identifier in the trace, unless this never records anything.
    #[must_use]
    pub fn session(&self) -> Option<Id> {
        self.0
            .as_ref()
            .map(|inner| lock(&inner.shared.output).session)
    }

    /// Continues a stored session on `branch`, after `step`. It does nothing for a child, whose steps belong
    /// to its parent's session, or once a step has been recorded.
    pub fn resume(&self, session: Id, branch: &str, step: Option<Id>) {
        let Some(inner) = self.0.as_ref().filter(|inner| !inner.child) else {
            return;
        };
        let (mut state, mut output) = (lock(&inner.state), lock(&inner.shared.output));
        if output.writer.is_none() && state.last.is_none() {
            (output.session, state.last) = (session, step);
            state.branch = Some(branch.into());
        }
    }

    /// Changes the level from the next step on. A new segment begins there, and what was not
    /// recorded before stays that way.
    pub fn set_level(&self, level: Level) {
        if let Some(inner) = &self.0 {
            lock(&inner.shared.output).level = level;
        }
    }

    /// The level that the next step will be recorded at.
    #[must_use]
    pub fn level(&self) -> Level {
        self.0
            .as_ref()
            .map_or(Level::Off, |inner| lock(&inner.shared.output).level)
    }

    /// Says which agent this records.
    pub fn set_agent(&self, agent: Agent) {
        if let Some(inner) = &self.0 {
            lock(&inner.state).agent = Some(agent);
        }
    }

    /// A tracer for a subagent in the same session. Its first step follows from the step that
    /// this agent is in.
    #[must_use]
    pub fn child(&self) -> Self {
        self.fork(false)
    }

    /// Records requests that this agent makes on the side, such as for a summary.
    #[must_use]
    pub fn beside(&self) -> Self {
        match self.level() {
            Level::Off => Self::off(),
            _ => self.fork(true),
        }
    }

    fn fork(&self, same_agent: bool) -> Self {
        Self(self.0.as_ref().map(|inner| {
            let state = lock(&inner.state);
            let open = state.open.as_ref().map(|open| open.step.step_id);
            let agent = state.agent.clone().filter(|_| same_agent);
            let state = State {
                agent,
                branch: state.branch.clone(),
                last: open.or(state.last),
                ..State::default()
            };
            Inner {
                child: inner.child || !same_agent,
                shared: Arc::clone(&inner.shared),
                state: Arc::new(Mutex::new(state)),
            }
        }))
    }

    /// Begins a step. If the one before it has not ended, it never will.
    ///
    /// # Errors
    /// Returns [`TraceError`] if that could not be written. Do not send the request then.
    pub fn begin(&self, begin: Begin<'_>) -> Result<(), TraceError> {
        let Some(Inner { shared, state, .. }) = &self.0 else {
            return Ok(());
        };
        let mut state = lock(state);
        state.open = None;
        if let Some(branch) = begin.branch {
            state.branch = Some(branch.into());
        }
        let mut output = lock(&shared.output);
        if output.level == Level::Off {
            output.writer = None;
            state.arrived.clear();
            state.notes.clear();
            state.stored = None;
            // The next step does not follow from the one before this gap.
            state.last = Some(begin.step);
            return Ok(());
        }
        let traces = match &output.traces {
            Some(traces) => traces.clone(),
            None => output.traces.insert(Traces::open(&shared.root)?).clone(),
        };
        // Before anything is written, or it could be deleted at once.
        let root_lock = shared_lock(&traces)?;
        let writer = output.writer(&traces)?;
        let session = output.session;
        drop(output);
        let mut segment = lock(&writer);
        // Earlier steps can be missing, if recording was off then or they were deleted.
        let parent = state.last.filter(|last| segment.knows(*last));
        segment.start(begin.step, parent)?;
        let level = segment.level();
        drop(segment);
        let notes = std::mem::take(&mut state.notes).into_iter();
        let step = Step {
            schema: schema(),
            step_id: begin.step,
            parent_step_id: parent,
            session_id: session,
            branch: state.branch.clone().unwrap_or_else(|| "main".into()),
            campaign: shared.campaign.clone(),
            turn: begin.turn,
            agent: state
                .agent
                .get_or_insert_with(|| Agent {
                    id: Id::generate(),
                    role: None,
                    depth: 0,
                })
                .clone(),
            replayed: shared.replayed.clone(),
            resolution: None,
            params: None,
            result: Outcome::Failed,
            stop_reason: None,
            usage: None,
            usd: None,
            timing: Timing {
                started_ms: now_ms(),
                ..Timing::default()
            },
            tools: Vec::new(),
            verdicts: Vec::new(),
            approvals: Vec::new(),
            events: notes.map(|what| Note { at_ms: 0, what }).collect(),
            data_class: begin.data_class,
            trace_level: level,
            content: (level >= Level::Full).then(StepContent::default),
            artefacts: (level == Level::FullArtifacts).then(Artefacts::default),
        };
        let stored = state
            .stored
            .take()
            .filter(|(segment, _)| Arc::ptr_eq(segment, &writer));
        let mut open = Open {
            step,
            traces,
            writer,
            began: Instant::now(),
            calls: Vec::new(),
            stored: stored.map(|(_, stored)| stored).unwrap_or_default(),
            problem: None,
            _lock: root_lock,
        };
        let arrived = std::mem::take(&mut state.arrived);
        if open.step.content.is_some() {
            let store = |message| open.put_json(&shared.scrubber.message(message));
            let arrived: Vec<_> = arrived.iter().map(store).collect();
            open.content(|content| content.arrived = arrived);
        }
        state.open = Some(open);
        Ok(())
    }

    /// Whether a step is being recorded.
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.0
            .as_ref()
            .is_some_and(|inner| lock(&inner.state).open.is_some())
    }

    /// A message from the user's side joined the conversation.
    pub fn arrived(&self, message: &Message) {
        if let Some(inner) = &self.0
            && self.level() >= Level::Full
        {
            lock(&inner.state).arrived.push(message.clone());
        }
    }

    /// Something happened. Between steps, it is noted in the next one.
    pub fn happened(&self, what: impl FnOnce() -> Happened) {
        let Some(inner) = &self.0 else { return };
        let mut state = lock(&inner.state);
        if let Some(open) = &mut state.open {
            let at_ms = millis(open.began);
            open.step.events.push(Note {
                at_ms,
                what: what(),
            });
        } else if lock(&inner.shared.output).level > Level::Off {
            state.notes.push(what());
        }
    }

    /// A model was chosen or refused.
    pub fn resolved(&self, resolution: impl FnOnce() -> Resolution) {
        self.with(|open, _| open.step.resolution = Some(resolution()));
    }

    /// A request is about to go out.
    ///
    /// # Errors
    /// Returns [`TraceError`] if its content could not be stored. Do not send it then. The step
    /// will stay without an end.
    pub fn requested(&self, request: &Request) -> Result<(), TraceError> {
        self.note_request(request);
        let Some(inner) = &self.0 else { return Ok(()) };
        let mut state = lock(&inner.state);
        match state.open.take_if(|open| open.problem.is_some()) {
            Some(Open {
                problem: Some(problem),
                ..
            }) => Err(problem),
            _ => Ok(()),
        }
    }

    fn note_request(&self, request: &Request) {
        self.with(|open, scrubber| {
            open.step.params = Some(Params {
                max_output_tokens: request.max_output_tokens,
            });
            if open.step.content.is_none() {
                return;
            }
            let pairs = open.stored.iter().zip(&request.messages);
            let same = pairs.take_while(|((old, _), new)| old == *new).count();
            open.stored.truncate(same);
            for message in &request.messages[same..] {
                let hash = open.put_json(&scrubber.message(message));
                open.stored.push((message.clone(), hash));
            }
            let messages = open.stored.iter().map(|(_, hash)| *hash).collect();
            let system = request.system.as_ref();
            let system = system.map(|system| open.put(scrubber.text(system).as_bytes()));
            let tools =
                (!request.tools.is_empty()).then(|| open.put_json(&scrubber.tools(&request.tools)));
            open.content(|content| {
                content.messages = messages;
                (content.system, content.offered_tools) = (system, tools);
            });
        });
    }

    /// The answer has begun.
    pub fn first_token(&self) {
        self.with(|open, _| {
            let now = millis(open.began);
            open.step.timing.first_token_ms.get_or_insert(now);
        });
    }

    /// The answer is complete. Its tool calls are about to run.
    pub fn answered(&self, answer: &Completion, usd: f64) {
        self.with(|open, scrubber| {
            open.step.timing.answered_ms = Some(millis(open.began));
            open.step.stop_reason = Some(answer.stop_reason);
            open.step.usage = answer.usage.map(|usage| Tokens {
                input: usage.input,
                output: usage.output,
                cache_read: usage.cache_read,
                cache_write: usage.cache_write,
            });
            open.step.usd = Some(usd);
            let is_call = |block: &&Content| matches!(block, Content::ToolCall { .. });
            let calls = answer.content.iter().filter(is_call).count();
            open.calls = vec![None; calls];
            open.step.tools = vec![ToolRun::default(); calls];
            if open.step.content.is_none() {
                return;
            }
            let blocks: Vec<_> = answer
                .content
                .iter()
                .filter_map(|block| open.block(block, scrubber))
                .collect();
            open.content(|content| {
                content.response = blocks;
                content.tool_results = vec![None; calls];
                content
                    .errors
                    .extend(answer.abort_reason.as_ref().map(|e| scrubber.text(e)));
            });
        });
    }

    /// A tool began to run. `call` counts the calls of the answer from 0, because providers can
    /// use an identifier twice.
    pub fn tool_started(&self, call: usize, name: &str) {
        self.with(|open, _| {
            if let (Some(began), Some(tool)) =
                (open.calls.get_mut(call), open.step.tools.get_mut(call))
            {
                *began = Some(Instant::now());
                tool.name = Some(name.into());
            }
        });
    }

    /// A call has its result, whether or not the tool ran.
    pub fn tool_finished(&self, call: usize, end: ToolEnd<'_>) {
        self.with(|open, scrubber| {
            let Some(tool) = open.step.tools.get_mut(call) else {
                return;
            };
            let began = open.calls[call];
            tool.ms = began.map(millis);
            tool.finishes = end.finishes;
            tool.sandbox_tier = began.and(end.sandbox_tier).map(Into::into);
            tool.exit = match began {
                None => Exit::NotRun,
                Some(_) if end.is_error => Exit::Error,
                Some(_) => Exit::Ok,
            };
            if open.step.content.is_some() {
                let hash = open.put(scrubber.text(end.output).as_bytes());
                open.content(|content| content.tool_results[call] = Some(hash));
            }
            if let Some(artefacts) = &mut open.step.artefacts {
                artefacts.read.extend(end.read);
                artefacts.written.extend(end.written);
            }
        });
    }

    /// The agent learned what the user has decided.
    pub fn decided(&self, action: &str, granted: bool) {
        self.with(|open, _| {
            let action = action.into();
            open.step.approvals.push(Approval { action, granted });
        });
    }

    /// Something went wrong. The text can quote the conversation, so it counts as content.
    pub fn error(&self, text: &str) {
        self.with(|open, scrubber| {
            open.content(|content| content.errors.push(scrubber.text(text)));
        });
    }

    /// Ends the step and writes it.
    ///
    /// # Errors
    /// Returns [`TraceError`] if any part of the step could not be written. Earlier steps are
    /// not affected.
    pub fn finish(&self, result: Outcome) -> Result<(), TraceError> {
        let Some(inner) = &self.0 else { return Ok(()) };
        let mut state = lock(&inner.state);
        let Some(mut open) = state.open.take() else {
            return Ok(());
        };
        if let Some(problem) = open.problem {
            return Err(problem);
        }
        open.step.result = result;
        open.step.timing.total_ms = millis(open.began);
        lock(&open.writer).finish(&open.step)?;
        state.last = Some(open.step.step_id);
        state.stored = Some((open.writer, open.stored));
        Ok(())
    }

    fn with(&self, work: impl FnOnce(&mut Open, &Scrubber)) {
        if let Some(inner) = &self.0
            && let Some(open) = &mut lock(&inner.state).open
        {
            work(open, &inner.shared.scrubber);
        }
    }
}

impl Output {
    /// The segment for the current level.
    fn writer(&mut self, traces: &Traces) -> Result<Writer, TraceError> {
        let reason = match &self.writer {
            Some(writer) => {
                let level = lock(writer).level();
                if level == self.level {
                    return Ok(Arc::clone(writer));
                }
                format!("the level changed from {level}")
            }
            None if traces.files(Some(self.session))?.is_empty() => "recording began".into(),
            None => "recording began again".into(),
        };
        let writer = SegmentWriter::create(traces, self.session, self.level, &reason)?;
        Ok(Arc::clone(self.writer.insert(Arc::new(Mutex::new(writer)))))
    }
}

impl Open {
    fn content(&mut self, work: impl FnOnce(&mut StepContent)) {
        if let Some(content) = &mut self.step.content {
            work(content);
        }
    }

    fn put(&mut self, content: &[u8]) -> ContentHash {
        if self.problem.is_none()
            && let Err(error) = self.traces.content().put(content)
        {
            self.problem = Some(error.into());
        }
        ContentHash::of(content)
    }

    fn put_json(&mut self, value: &impl Serialize) -> ContentHash {
        let text = serde_json::to_vec(value).unwrap_or_else(|error| {
            self.problem
                .get_or_insert(StoreError::Unstorable(error).into());
            Vec::new()
        });
        self.put(&text)
    }

    fn block(&mut self, block: &Content, scrubber: &Scrubber) -> Option<Block> {
        Some(match block {
            Content::Text { text } => Block::Output {
                text: self.put(scrubber.text(text).as_bytes()),
            },
            Content::Reasoning { text, opaque } => Block::Reasoning {
                text: self.put(scrubber.text(text).as_bytes()),
                signature: opaque
                    .as_ref()
                    .map_or(Signature::NotSent, |opaque| Signature::Opaque {
                        issuer: opaque.issuer.to_string(),
                        data: opaque.data.clone(),
                        encrypted: opaque.encrypted,
                    }),
            },
            Content::ToolCall {
                id,
                name,
                arguments,
            } => Block::ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: self.put_json(&scrubber.value(arguments)),
            },
            // Models do not answer with these.
            Content::Image { .. } | Content::ToolResult { .. } => return None,
        })
    }
}

fn millis(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
