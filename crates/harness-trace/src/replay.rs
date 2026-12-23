use crate::{Exit, Happened, Line, Mode, Replayed, Resolution, Step, TraceError, Traces, io_error};
use harness_ai::{Content, Message, ModelId, Role};
use harness_store::{DataClass, Id, secrets};
use std::collections::{HashMap, HashSet};
use tempfile::TempDir;

/// The way through a session to one of its steps.
#[derive(Clone, Debug, PartialEq)]
pub struct Trajectory {
    /// The main agent's steps, each followed from the one before it, and its requests for
    /// summaries. They are in the order in which they began.
    pub steps: Vec<Step>,
    /// Steps after which something began that never ended, so that it is unknown what followed.
    pub broken_after: HashSet<Id>,
    /// The most sensitive that the session ever was, on this way or another. Whatever goes on
    /// from here must not be treated as less.
    pub data_class: Option<DataClass>,
}

impl Trajectory {
    /// The last step of the main agent.
    #[must_use]
    pub fn last(&self) -> Option<&Step> {
        self.steps.iter().rev().find(|step| step.turn > 0)
    }

    /// What a replay of it says about its origin.
    #[must_use]
    pub fn origin(&self, mode: Mode) -> Option<Replayed> {
        let last = self.last()?;
        let resolution = last.resolution.as_ref();
        Some(Replayed {
            mode,
            session_id: last.session_id,
            step_id: last.step_id,
            model: resolution.and_then(|resolution| resolution.model.clone()),
        })
    }
}

impl Step {
    /// Whether the conversation was shortened while the step waited for its answer.
    #[must_use]
    pub fn was_shortened(&self) -> bool {
        let during = |what: &Happened| matches!(what, Happened::Compaction { moment, .. } if moment == "overflow");
        self.events.iter().any(|note| during(&note.what))
    }

    /// Whether the provider said that the conversation is too long.
    #[must_use]
    pub fn overflowed(&self) -> bool {
        let mut events = self.events.iter();
        events.any(|note| note.what == Happened::Overflow)
    }
}

impl Traces {
    /// The way to the step `until` of the main agent, or to its latest step.
    ///
    /// # Errors
    /// Returns [`TraceError::UnknownStep`] if there is no such step,
    /// [`TraceError::NoContent`] if a step was recorded without content, or another error if a
    /// file cannot be read.
    pub fn trajectory(&self, session: Id, until: Option<Id>) -> Result<Trajectory, TraceError> {
        let mut started = Vec::new();
        let mut ended = HashMap::<Id, Step>::new();
        self.lines(session, |line| match line {
            Line::Started(start) => started.push(start),
            Line::Step(step) => {
                ended.insert(step.step_id, *step);
            }
            _ => {}
        })?;
        let data_class = ended.values().filter_map(|step| step.data_class).max();
        let is_main = |id: &Id| {
            let step: Option<&Step> = ended.get(id);
            step.is_some_and(|step| step.agent.depth == 0 && step.turn > 0)
        };
        let latest = || started.iter().rev().map(|s| s.step_id).find(is_main);
        let tip = until
            .or_else(latest)
            .ok_or(TraceError::UnknownStep(session))?;
        if !is_main(&tip) {
            return Err(TraceError::UnknownStep(tip));
        }
        let parents: HashMap<_, _> = started
            .iter()
            .map(|start| (start.step_id, start.parent_step_id))
            .collect();
        let (mut path, mut next) = (HashSet::new(), Some(tip));
        while let Some(step) = next.filter(|step| path.insert(*step)) {
            next = parents.get(&step).copied().flatten();
        }
        let on_path = |parent: Option<Id>| parent.is_some_and(|parent| path.contains(&parent));
        let (mut steps, mut broken_after) = (Vec::new(), HashSet::new());
        for start in &started {
            let Some(step) = ended.remove(&start.step_id) else {
                broken_after.extend(start.parent_step_id);
                continue;
            };
            let side = step.agent.depth == 0 && step.turn == 0 && on_path(step.parent_step_id);
            if path.contains(&step.step_id) || side {
                if step.content.is_none() {
                    return Err(TraceError::NoContent(step.step_id));
                }
                steps.push(step);
            }
        }
        Ok(Trajectory {
            steps,
            broken_after,
            data_class,
        })
    }

    /// The conversation before a step, without the messages that arrived for it. `None` if it is
    /// not known, because the conversation was shortened during the step.
    ///
    /// # Errors
    /// Returns [`TraceError`] if a message cannot be read.
    pub fn conversation_before(&self, step: &Step) -> Result<Option<Vec<Message>>, TraceError> {
        let content = step.content.as_ref();
        let content = content.ok_or(TraceError::NoContent(step.step_id))?;
        let before = content.messages.strip_suffix(&content.arrived[..]);
        match before.filter(|_| !step.was_shortened()) {
            Some(before) => self.messages(before).map(Some),
            None => Ok(None),
        }
    }

    /// The conversation after a step: what was sent, the answer, and the results of its calls.
    /// With a `model`, that model's reasoning stays in it. Without one there is no reasoning,
    /// and any model can go on. There is none either if credentials were removed from the
    /// conversation, because signatures do not match it then.
    ///
    /// # Errors
    /// Returns [`TraceError::ForeignSignature`] if another model than `model` signed reasoning
    /// in it, or another error if a message cannot be read.
    pub fn conversation_after(
        &self,
        step: &Step,
        model: Option<&ModelId>,
    ) -> Result<Vec<Message>, TraceError> {
        let content = step.content.as_ref();
        let content = content.ok_or(TraceError::NoContent(step.step_id))?;
        let mut messages = self.messages(&content.messages)?;
        let answer = self.answer(step)?;
        if let Some(answer) = answer.filter(|answer| !answer.content.is_empty()) {
            let calls = answer.content.iter().filter_map(|block| match block {
                Content::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            });
            let outputs = calls.zip(self.tool_results(step)?).zip(&step.tools);
            let results = outputs.filter_map(|((call_id, output), tool)| {
                Some(Content::ToolResult {
                    call_id,
                    output: output?,
                    is_error: tool.exit != Exit::Ok,
                })
            });
            let results: Vec<_> = results.collect();
            let resolution = step.resolution.as_ref();
            let by = resolution.and_then(|resolution| resolution.model.as_ref());
            messages.push(Message {
                role: Role::Assistant,
                model: by.and_then(|model| model.parse().ok()),
                content: answer.content,
            });
            if !results.is_empty() {
                messages.push(Message::user(results));
            }
        }
        if let Some(model) = model {
            refuse_foreign(step.step_id, &messages, model)?;
        }
        let text = serde_json::to_string(&messages).unwrap_or_default();
        if model.is_none() || text.contains(secrets::REDACTED) {
            for message in &mut messages {
                let reasoning = |block: &Content| matches!(block, Content::Reasoning { .. });
                message.content.retain(|block| !reasoning(block));
            }
            messages.retain(|message| !message.content.is_empty());
        }
        Ok(messages)
    }

    /// A folder for a replay's own trace, inside the trace root. It is deleted with the guard.
    ///
    /// # Errors
    /// Returns [`TraceError`] if it cannot be created.
    pub fn scratch(&self) -> Result<(TempDir, Self), TraceError> {
        let folder = tempfile::Builder::new()
            .prefix("replay-")
            .tempdir_in(self.root())
            .map_err(|error| io_error(self.root().display(), error))?;
        let traces = Self::open(folder.path())?;
        Ok((folder, traces))
    }
}

/// Refuses to give reasoning that one model signed to another (FR-5.3).
fn refuse_foreign(step: Id, messages: &[Message], model: &ModelId) -> Result<(), TraceError> {
    for block in messages.iter().flat_map(|message| &message.content) {
        if let Content::Reasoning {
            opaque: Some(opaque),
            ..
        } = block
            && opaque.issuer != *model
        {
            return Err(TraceError::ForeignSignature {
                step,
                issuer: opaque.issuer.to_string(),
                model: model.to_string(),
            });
        }
    }
    Ok(())
}

/// What is different when a step ran again with the same answers, if anything is. Identifiers,
/// times, retries and the exact size a model needs do not count.
#[must_use]
pub fn difference(recorded: &Step, again: &Step) -> Option<&'static str> {
    if (recorded.turn == 0) != (again.turn == 0) {
        return Some("which requests are made");
    }
    let (Some(old), Some(new)) = (&recorded.content, &again.content) else {
        return Some("the trace level");
    };
    let tools = |step: &Step| -> Vec<_> {
        let tools = step.tools.iter();
        tools
            .map(|tool| (tool.name.clone(), tool.exit, tool.finishes))
            .collect()
    };
    let checks = [
        ("the system prompt", old.system == new.system),
        (
            "the tools that are offered",
            old.offered_tools == new.offered_tools,
        ),
        ("compaction", compactions(recorded) == compactions(again)),
        ("the messages that are sent", old.messages == new.messages),
        ("the choice of model", choice(recorded) == choice(again)),
        ("the parameters", recorded.params == again.params),
        ("the answer", old.response == new.response),
        ("the tool calls", tools(recorded) == tools(again)),
        ("the results of tools", old.tool_results == new.tool_results),
        ("the verdicts", recorded.verdicts == again.verdicts),
        ("how the step ended", recorded.result == again.result),
    ];
    let different = checks.into_iter().find(|(_, same)| !same);
    different.map(|(what, _)| what)
}

/// Sizes before and after, or nothing for one that failed. The moment does not count, because
/// the same work can be cut into runs differently.
fn compactions(step: &Step) -> Vec<Option<(usize, usize)>> {
    let events = step.events.iter().filter_map(|note| match note.what {
        Happened::Compaction { before, after, .. } => Some(Some((before, after))),
        Happened::CompactionFailed { .. } => Some(None),
        Happened::Retry { .. } | Happened::Overflow => None,
    });
    events.collect()
}

/// The part of a decision that a replay must repeat. It pins the model where the user had chosen
/// it, so who chose does not count.
fn choice(step: &Step) -> Option<Resolution> {
    let mut resolution = step.resolution.clone()?;
    resolution
        .required
        .retain(|need| !need.starts_with("context>="));
    Some(Resolution {
        winning_scope: None,
        winning_rule: None,
        considered: Vec::new(),
        skipped: Vec::new(),
        reason: None,
        ..resolution
    })
}
