//! A scripted model, configurable tools and helpers shared by the core's tests.
#![allow(dead_code, reason = "each test binary uses a different part")]

use harness_ai::{
    Assembler, BoxFuture, Catalogue, Completion, Content, Event, Interrupted, Message,
    ModelDescriptor, ModelId, Opaque, Provider, ProviderError, Request, Role, StopReason, Usage,
};
use harness_core::{Agent, AgentEvent, Config, EventKind, Handle, Outcome, RunOptions, Safety};
use harness_ext::{Command, Ended, Tool, ToolContext, ToolFault, ToolOutput};
use harness_route::{Policy, Router};
use harness_sandbox::{AuditLog, Outbound, Recorder, Sandbox, SandboxError, Tier, Watcher};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::mpsc;

/// What the scripted model does with one request.
pub enum Step {
    /// Answers with text.
    Say(&'static str),
    /// Reasons, then calls tools, named with their arguments.
    Calls(Vec<(&'static str, Value)>),
    /// Calls a tool with arguments that are not JSON.
    BadJson(&'static str),
    /// Sends the start of an answer, then nothing until nobody listens any more.
    Hold(Part),
    /// Sends some text, then the connection breaks.
    Cut(&'static str),
    /// Stops for this reason after some text.
    Stop(StopReason),
    /// Produces no answer.
    Fail(ProviderError),
}

#[derive(Clone, Copy, Debug)]
pub enum Part {
    Nothing,
    Reasoning,
    Text,
    Arguments,
}

pub struct Scripted {
    pub models: Vec<ModelDescriptor>,
    steps: Mutex<VecDeque<Step>>,
    pub requests: Mutex<Vec<Request>>,
    /// Reported for each answer.
    pub usage: Usage,
    /// Reported instead for an answer that breaks off.
    pub usage_when_cut: Usage,
}

impl Scripted {
    pub fn request(&self, index: usize) -> Request {
        self.requests.lock().unwrap()[index].clone()
    }

    pub fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    async fn answer(
        &self,
        request: &Request,
        step: Step,
        events: mpsc::Sender<Event>,
    ) -> Result<Completion, ProviderError> {
        if let Step::Fail(error) = step {
            return Err(error);
        }
        let gone = events.clone();
        let mut out = Assembler::new(request.model.clone(), events);
        Ok(match self.write(step, &mut out, gone).await {
            Ok(StopReason::Aborted) | Err(_) => {
                out.abort("the stream ended early", Some(self.usage_when_cut))
            }
            Ok(reason) => out.finish(reason, Some(self.usage)),
        })
    }

    async fn write(
        &self,
        step: Step,
        out: &mut Assembler,
        listener: mpsc::Sender<Event>,
    ) -> Result<StopReason, Interrupted> {
        let turn = self.count();
        Ok(match step {
            Step::Say(text) => {
                out.text(text).await?;
                StopReason::EndTurn
            }
            Step::Calls(calls) => {
                out.reasoning("hm").await?;
                out.opaque("c2ln");
                for (key, (name, arguments)) in (0..).zip(calls) {
                    out.tool_call(key, &format!("call-{turn}-{key}"), name)
                        .await?;
                    out.arguments(key, &arguments.to_string()).await?;
                }
                StopReason::ToolUse
            }
            Step::BadJson(name) => {
                out.tool_call(0, "bad", name).await?;
                out.arguments(0, "{\"n\": ").await?;
                StopReason::ToolUse
            }
            Step::Hold(part) => {
                match part {
                    Part::Nothing => {}
                    Part::Reasoning => out.reasoning("thinking").await?,
                    Part::Text => out.text("partial").await?,
                    Part::Arguments => {
                        out.tool_call(0, "held", "echo").await?;
                        out.arguments(0, "{\"n\"").await?;
                    }
                }
                listener.closed().await;
                StopReason::Aborted
            }
            Step::Cut(text) => {
                out.text(text).await?;
                StopReason::Aborted
            }
            Step::Stop(reason) => {
                out.text("so far").await?;
                reason
            }
            Step::Fail(_) => unreachable!("handled by the caller"),
        })
    }
}

impl Provider for Scripted {
    fn models(&self) -> &[ModelDescriptor] {
        &self.models
    }

    fn stream<'a>(
        &'a self,
        request: &'a Request,
        events: mpsc::Sender<Event>,
    ) -> BoxFuture<'a, Result<Completion, ProviderError>> {
        self.requests.lock().unwrap().push(request.clone());
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Step::Say("done"));
        Box::pin(self.answer(request, step, events))
    }
}

type Work =
    dyn Fn(Value, ToolContext) -> BoxFuture<'static, Result<ToolOutput, ToolFault>> + Send + Sync;

/// A tool made from a closure. It takes `{"n": integer}`.
pub struct Fake {
    pub name: &'static str,
    pub exclusive: bool,
    pub resource: Option<&'static str>,
    pub reads: Option<&'static str>,
    /// Instead of the usual one.
    pub schema: Option<Value>,
    pub work: Box<Work>,
}

impl Tool for Fake {
    fn name(&self) -> &str {
        self.name
    }

    fn version(&self) -> &'static str {
        "1.2.0"
    }

    fn description(&self) -> &'static str {
        "A test tool."
    }

    fn input_schema(&self) -> Value {
        self.schema.clone().unwrap_or_else(|| json!({"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]}))
    }

    fn is_exclusive(&self, _: &Value) -> bool {
        self.exclusive
    }

    fn resources(&self, _: &Value) -> Vec<String> {
        self.resource.iter().map(ToString::to_string).collect()
    }

    fn reads(&self, _: &Value) -> Vec<String> {
        self.reads.iter().map(ToString::to_string).collect()
    }

    fn run(
        &self,
        arguments: Value,
        context: ToolContext,
    ) -> BoxFuture<'_, Result<ToolOutput, ToolFault>> {
        (self.work)(arguments, context)
    }
}

pub fn fake<F, W>(name: &'static str, work: W) -> Fake
where
    F: Future<Output = Result<ToolOutput, ToolFault>> + Send + 'static,
    W: Fn(Value, ToolContext) -> F + Send + Sync + 'static,
{
    let work = Box::new(move |arguments, context| -> BoxFuture<'static, _> {
        Box::pin(work(arguments, context))
    });
    Fake {
        name,
        exclusive: false,
        resource: None,
        reads: None,
        schema: None,
        work,
    }
}

/// Returns its `n` as text.
pub fn echo() -> Fake {
    fake("echo", |arguments, _| async move {
        Ok(ToolOutput::text(arguments["n"].to_string()))
    })
}

/// Sleeps `n` milliseconds and notes when it starts and ends.
pub fn sleeper(name: &'static str, log: &Log) -> Fake {
    let log = log.clone();
    fake(name, move |arguments, _| {
        let log = log.clone();
        async move {
            let n = arguments["n"].as_u64().unwrap();
            log.add(format!("+{n}"));
            tokio::time::sleep(Duration::from_millis(n)).await;
            log.add(format!("-{n}"));
            Ok(ToolOutput::text(n.to_string()))
        }
    })
}

#[derive(Clone, Default)]
pub struct Log(Arc<Mutex<Vec<String>>>);

impl Log {
    pub fn add(&self, entry: impl Into<String>) {
        self.0.lock().unwrap().push(entry.into());
    }

    pub fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

pub fn n(value: u64) -> Value {
    json!({"n": value})
}

pub struct Rig {
    pub agent: Agent,
    pub handle: Handle,
    pub events: mpsc::Receiver<AgentEvent>,
    pub provider: Arc<Scripted>,
}

pub fn router(policy: &str) -> Arc<Router> {
    router_with(policy, "")
}

pub fn router_with(user: &str, workspace: &str) -> Arc<Router> {
    let policy = |text| Policy::from_toml(text).unwrap();
    let catalogue = Catalogue::from_toml(include_str!("acme.toml")).unwrap();
    Arc::new(Router::new(catalogue, policy(user), policy(workspace)))
}

pub fn scripted(steps: Vec<Step>) -> Arc<Scripted> {
    Arc::new(Scripted {
        models: Catalogue::from_toml(include_str!("acme.toml"))
            .unwrap()
            .models,
        steps: Mutex::new(steps.into()),
        requests: Mutex::default(),
        usage_when_cut: Usage {
            input: 10,
            output: 1,
            ..Usage::default()
        },
        usage: Usage {
            input: 10,
            output: 1000,
            ..Usage::default()
        },
    })
}

pub fn rig(steps: Vec<Step>, tools: Vec<Fake>) -> Rig {
    rig_with(steps, tools, "", |_| {})
}

pub fn rig_with(
    steps: Vec<Step>,
    tools: Vec<Fake>,
    policy: &str,
    change: impl FnOnce(&mut Config),
) -> Rig {
    let provider = scripted(steps);
    let mut config = guarded(router(policy), vec![provider.clone()]);
    config.tools = tools
        .into_iter()
        .map(|tool| Arc::new(tool) as Arc<dyn Tool>)
        .collect();
    change(&mut config);
    let (send, events) = mpsc::channel(10_000);
    let agent = Agent::new(config, send).unwrap();
    Rig {
        handle: agent.handle(),
        agent,
        events,
        provider,
    }
}

impl Rig {
    pub async fn run(&mut self, prompt: &str) -> Outcome {
        self.agent
            .run(Some(prompt.into()), RunOptions::default())
            .await
            .outcome
    }

    pub fn drain(&mut self) -> Vec<AgentEvent> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }

    /// The conversation as short text: `user: go`, `call: echo`, `result: 1`.
    pub fn transcript(&self) -> Vec<String> {
        transcript(self.agent.history())
    }
}

pub fn transcript(messages: &[Message]) -> Vec<String> {
    let line = |role: Role, content: &Content| match content {
        Content::Text { text } if role == Role::User => format!("user: {text}"),
        Content::Text { text } => format!("model: {text}"),
        Content::Image { .. } => "image".into(),
        Content::Reasoning { .. } => "reasoning".into(),
        Content::ToolCall { name, .. } => format!("call: {name}"),
        Content::ToolResult {
            output,
            is_error: false,
            ..
        } => format!("result: {output}"),
        Content::ToolResult { output, .. } => format!("error: {output}"),
    };
    messages
        .iter()
        .flat_map(|m| m.content.iter().map(move |c| line(m.role, c)))
        .collect()
}

/// Panics unless every tool call is answered exactly once, in order, by the next message.
pub fn assert_valid(messages: &[Message]) {
    let calls = |message: &Message| -> Vec<String> {
        let id = |c: &Content| match c {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        };
        message.content.iter().filter_map(id).collect()
    };
    let results = |message: &Message| -> Vec<String> {
        let id = |c: &Content| match c {
            Content::ToolResult { call_id, .. } => Some(call_id.clone()),
            _ => None,
        };
        message.content.iter().filter_map(id).collect()
    };
    let mut open = Vec::new();
    for message in messages {
        assert!(
            !message.content.is_empty(),
            "an empty message: {messages:#?}"
        );
        assert_eq!(
            results(message),
            open,
            "calls and results differ: {messages:#?}"
        );
        open = calls(message);
    }
    assert!(open.is_empty(), "unanswered calls: {open:?}");
}

/// Panics unless exactly one `Settled` arrived, as the last event.
pub fn assert_settled_once(events: &[AgentEvent]) {
    let settled = |e: &&AgentEvent| matches!(e.kind, EventKind::Settled { .. });
    assert_eq!(events.iter().filter(settled).count(), 1, "{events:#?}");
    assert!(
        events.last().as_ref().is_some_and(settled),
        "{:?}",
        events.last()
    );
}

pub fn text(text: &str) -> Content {
    Content::Text { text: text.into() }
}

pub fn signature(model: &ModelId) -> Opaque {
    Opaque {
        issuer: model.clone(),
        data: "c2ln".into(),
        encrypted: false,
    }
}

/// A configuration whose tools may run. [`Config::new`] on its own refuses every call.
pub fn guarded(router: Arc<Router>, providers: Vec<Arc<dyn Provider>>) -> Config {
    let mut config = Config::new(router, providers);
    let (sandbox, audit) = (Pretend::working(), Notes::default());
    config.safety = Some(Safety::new(Arc::new(sandbox), Arc::new(audit)));
    config
}

enum Behaviour {
    Works,
    Broken(&'static str),
    /// Passes the check, but cannot run anything.
    FailsLater(&'static str),
    /// Fails the first check only.
    Recovers(AtomicBool),
    /// Never answers.
    Stuck,
}

/// A sandbox that only pretends to run programs. `sleep` never ends by itself.
pub struct Pretend {
    behaviour: Behaviour,
    tier: Tier,
    programs: Log,
    stopped: Arc<AtomicBool>,
    /// What programs can see.
    pub credentials: Vec<String>,
    /// What programs ask of the internet.
    pub requests: Vec<Outbound>,
}

impl Pretend {
    fn new(behaviour: Behaviour) -> Self {
        Self {
            behaviour,
            tier: Tier::Process,
            programs: Log::default(),
            stopped: Arc::default(),
            credentials: Vec::new(),
            requests: Vec::new(),
        }
    }

    pub fn working() -> Self {
        Self::new(Behaviour::Works)
    }

    pub fn broken(reason: &'static str) -> Self {
        Self::new(Behaviour::Broken(reason))
    }

    pub fn failing_later(reason: &'static str) -> Self {
        Self::new(Behaviour::FailsLater(reason))
    }

    pub fn recovering() -> Self {
        Self::new(Behaviour::Recovers(AtomicBool::new(false)))
    }

    pub fn stuck() -> Self {
        Self::new(Behaviour::Stuck)
    }

    /// The same, but of another kind.
    pub fn of(self, tier: Tier) -> Self {
        Self { tier, ..self }
    }

    /// What it was asked to run.
    pub fn programs(&self) -> Vec<String> {
        self.programs.entries()
    }

    /// Whether a program was stopped before it ended.
    pub fn was_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }
}

/// Notes that the future that holds it was dropped.
struct Dropped(Arc<AtomicBool>);

impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn unavailable(reason: &str) -> SandboxError {
    let (tier, reason) = (Tier::Process, reason.into());
    SandboxError::Unavailable { tier, reason }
}

impl Sandbox for Pretend {
    fn tier(&self) -> Tier {
        self.tier
    }

    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async {
            match self.behaviour {
                Behaviour::Works | Behaviour::FailsLater(_) => Ok(()),
                Behaviour::Broken(reason) => Err(unavailable(reason)),
                Behaviour::Recovers(ref before) if !before.swap(true, Ordering::SeqCst) => {
                    Err(unavailable("not yet"))
                }
                Behaviour::Recovers(_) => Ok(()),
                Behaviour::Stuck => std::future::pending().await,
            }
        })
    }

    fn credentials(&self) -> Vec<String> {
        self.credentials.clone()
    }

    fn hosts(&self, _: &Command) -> Vec<String> {
        self.requests.iter().map(|one| one.host.clone()).collect()
    }

    fn run_watched(
        &self,
        command: Command,
        record: Recorder,
        _: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        Box::pin(async move {
            let is_sleep = command.program == "sleep";
            self.programs.add(command.program);
            if let Behaviour::FailsLater(reason) = self.behaviour {
                return Err(unavailable(reason));
            }
            for request in &self.requests {
                // A program need not say that something went wrong.
                let _ = record(request);
            }
            if is_sleep {
                let _dropped = Dropped(self.stopped.clone());
                std::future::pending::<()>().await;
            }
            Ok(Ended::default())
        })
    }
}

/// An audit log in memory.
#[derive(Default)]
pub struct Notes {
    entries: Mutex<Vec<(String, Value)>>,
    is_full: bool,
    /// The only action that cannot be added.
    pub rejects: Option<&'static str>,
}

impl Notes {
    /// One that nothing can be added to.
    pub fn full() -> Self {
        Self {
            is_full: true,
            ..Self::default()
        }
    }

    pub fn entries(&self) -> Vec<(String, Value)> {
        self.entries.lock().unwrap().clone()
    }
}

impl AuditLog for Notes {
    fn write(&self, _: &str, action: &str, detail: &Value) -> Result<(), String> {
        if self.is_full || self.rejects == Some(action) {
            return Err("the disk is full".into());
        }
        let entry = (action.into(), detail.clone());
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }
}
