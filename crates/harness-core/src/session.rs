//! What a stored conversation consists of, and how an interrupted one is made whole (FR-4.1,
//! FR-4.2).

use crate::Moment;
use harness_ai::{Content, Message, Role, ToolSpec};
use harness_route::{DataClass, Pin};
use harness_store::{Session, StoreError};
use harness_types::Id;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

/// Files the agent has used, as its tools name them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Files {
    /// Read, without being changed in the same call.
    pub read: BTreeSet<String>,
    /// Created or changed.
    pub changed: BTreeSet<String>,
}

impl Files {
    pub(crate) fn add(&mut self, other: Self) {
        self.read.extend(other.read);
        self.changed.extend(other.changed);
    }

    fn is_empty(&self) -> bool {
        self.read.is_empty() && self.changed.is_empty()
    }
}

/// What a model is told besides the conversation. Reasoning is signed together with it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Setup {
    pub system: Option<String>,
    pub tools: Vec<ToolSpec>,
}

/// One line of a session file. Changing what is written here needs a new format version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Record {
    /// A message joined the conversation. Results of tool calls are [`Self::Result`]s instead.
    Message {
        message: Message,
        /// Size of the conversation up to and including this answer, as the provider counted it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens: Option<u64>,
        /// The turn that produced this answer.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<Id>,
        /// It comes from elsewhere, so nothing is known about when its tools ran.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        imported: bool,
    },
    /// A tool is about to run. `call` counts the calls of the latest answer from 0.
    Started { call: usize },
    /// A call has its result.
    Result {
        call: usize,
        result: Content,
        #[serde(default, skip_serializing_if = "Files::is_empty")]
        files: Files,
    },
    /// The instructions or tools are different from here on.
    Setup(Setup),
    /// The user chose a model for the session, or withdrew the choice.
    Pin { model: Option<Pin> },
    /// The session's data class changed.
    Class {
        class: Option<DataClass>,
        reason: String,
    },
    /// Models see `context` from here on, instead of the conversation so far.
    Compacted {
        moment: Moment,
        context: Vec<Message>,
    },
    /// The conversation went on from its first `keep` messages as `messages`. This is one record
    /// so that a repair is either there or not.
    Repaired {
        keep: usize,
        messages: Vec<Message>,
        context: Vec<Message>,
    },
}

/// A conversation stored in a file, which other processes cannot open meanwhile.
#[derive(Debug)]
pub struct SessionLog {
    session: Session<Record>,
    tip: Option<Id>,
}

impl SessionLog {
    /// Starts a new session file.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the file exists or cannot be written.
    pub fn create(path: &Path) -> Result<Self, StoreError> {
        let session = Session::create(path)?;
        Ok(Self { session, tip: None })
    }

    /// Opens a session where it was last worked on. If that work was interrupted, records are
    /// added that make the conversation acceptable to every provider. No tool is run again.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the file cannot be read, is in use, or needs a repair that
    /// cannot be written.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let session = Session::open(path)?;
        let tip = session.entries().last().map(|entry| entry.id);
        let mut log = Self { session, tip };
        log.repair(true)?;
        Ok(log)
    }

    /// Opens a session at an earlier point, to go on from there separately. What came later stays
    /// in the file.
    ///
    /// # Errors
    /// As [`Self::open`], and if there is no such point.
    pub fn open_at(path: &Path, point: Id) -> Result<Self, StoreError> {
        let session = Session::open(path)?;
        session.path_to(point)?;
        let mut log = Self {
            session,
            tip: Some(point),
        };
        log.repair(false)?;
        Ok(log)
    }

    /// The conversation, and the point after each message for [`Self::open_at`]. Messages that
    /// were repaired together share a point.
    #[must_use]
    pub fn points(&self) -> Vec<(Id, Message)> {
        self.replay().history
    }

    /// The session's identifier.
    #[must_use]
    pub fn id(&self) -> Id {
        self.session.id()
    }

    /// Gives a new branch its first entry, which names it. The entry repeats the user's choice of
    /// model and changes nothing.
    pub(crate) fn begin_branch(&mut self) -> Result<(), StoreError> {
        let mut entries = self.session.entries().iter();
        if self.tip.is_some() && entries.any(|entry| entry.parent == self.tip) {
            let model = self.replay().pin;
            self.append(Record::Pin { model })?;
        }
        Ok(())
    }

    /// `main`, or the first entry of the latest branch that leads here.
    pub(crate) fn branch(&self) -> String {
        let path = self.tip.and_then(|tip| self.session.path_to(tip).ok());
        let mut first = HashMap::new();
        for entry in self.session.entries() {
            first.entry(entry.parent).or_insert(entry.id);
        }
        let mut path = path.unwrap_or_default().into_iter().rev();
        let branched = path.find(|entry| first.get(&entry.parent) != Some(&entry.id));
        branched.map_or_else(|| "main".into(), |entry| entry.id.to_string())
    }

    /// The step that gave the latest answer.
    pub(crate) fn last_step(&self) -> Option<Id> {
        let path = self.tip.and_then(|tip| self.session.path_to(tip).ok())?;
        path.into_iter().rev().find_map(|entry| match &entry.data {
            Record::Message { step, .. } => *step,
            _ => None,
        })
    }

    /// Lines of the file that could not be read, counted from 1.
    #[must_use]
    pub fn damaged_lines(&self) -> &[usize] {
        self.session.damaged_lines()
    }

    /// Adds a message from elsewhere as it is. What does not fit is repaired when the session is
    /// opened next.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn import(&mut self, message: Message) -> Result<(), StoreError> {
        self.append(Record::Message {
            message,
            tokens: None,
            step: None,
            imported: true,
        })
    }

    /// Changes how sensitive the session's data is. This is the only way to lower it, so ask the
    /// user first; the reason is kept in the file.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn reclassify(&mut self, class: Option<DataClass>, reason: &str) -> Result<(), StoreError> {
        let reason = reason.into();
        self.append(Record::Class { class, reason })
    }

    pub(crate) fn append(&mut self, record: Record) -> Result<(), StoreError> {
        self.tip = Some(self.session.append(self.tip, record)?);
        Ok(())
    }

    pub(crate) fn replay(&self) -> Replay {
        let mut replay = Replay::default();
        let path = self.tip.and_then(|tip| self.session.path_to(tip).ok());
        for entry in path.unwrap_or_default() {
            replay.apply(entry.id, entry.data.clone());
        }
        // The class protects the whole file. Going back to a point before it was raised must not
        // lower it.
        let mut entries = self.session.entries().iter().rev();
        replay.class = entries
            .find_map(|entry| match &entry.data {
                Record::Class { class, .. } => Some(*class),
                _ => None,
            })
            .flatten();

        replay
    }

    /// Completes the conversation. `latest` means that nothing came after it, so a tool with no
    /// record of a start never ran.
    pub(crate) fn repair(&mut self, latest: bool) -> Result<(), StoreError> {
        if let Some(open) = self.replay().open {
            for (call, id) in open.calls.iter().enumerate() {
                if open.results[call].is_none() {
                    let text = match (open.started[call], latest && !open.imported) {
                        (true, _) => INTERRUPTED,
                        (false, true) => NEVER_STARTED,
                        (false, false) => UNRECORDED,
                    };
                    let (result, files) = (failure(id, text), Files::default());
                    self.append(Record::Result {
                        call,
                        result,
                        files,
                    })?;
                }
            }
        }
        let replay = self.replay();
        let history = replay.messages();
        let (healed, context) = (heal(&history), heal(&replay.context));
        if healed == history && context == replay.context {
            return Ok(());
        }
        let keep = same(&history, &healed);
        // Reasoning is signed together with everything before it, which is different now.
        let start = same(&replay.context, &context);
        let mut kept = context[..start].to_vec();
        kept.extend(without_reasoning(&context[start..]));
        let messages = healed[keep..].to_vec();
        self.append(Record::Repaired {
            keep,
            messages,
            context: kept,
        })
    }
}

/// The state that a session's records add up to.
#[derive(Debug, Default)]
pub(crate) struct Replay {
    pub history: Vec<(Id, Message)>,
    /// What is sent to models.
    pub context: Vec<Message>,
    /// A provider's count of tokens, and how many messages of the context it covers.
    pub measured: Option<(u64, usize)>,
    pub setup: Option<Setup>,
    pub pin: Option<Pin>,
    pub class: Option<DataClass>,
    pub files: Files,
    open: Option<OpenBatch>,
}

/// An answer whose calls do not all have results yet.
#[derive(Debug)]
struct OpenBatch {
    calls: Vec<String>,
    started: Vec<bool>,
    results: Vec<Option<Content>>,
    imported: bool,
    /// The latest record that belongs to it.
    at: Id,
}

impl Replay {
    pub fn messages(&self) -> Vec<Message> {
        let messages = self.history.iter().map(|(_, message)| message.clone());
        messages.collect()
    }

    fn apply(&mut self, id: Id, record: Record) {
        match record {
            Record::Message {
                message,
                tokens,
                imported,
                ..
            } => {
                self.close();
                let calls = calls(&message);
                self.push(id, message);
                if let Some(tokens) = tokens {
                    self.measured = Some((tokens, self.context.len()));
                }
                if !calls.is_empty() {
                    self.open = Some(OpenBatch {
                        started: vec![false; calls.len()],
                        results: vec![None; calls.len()],
                        calls,
                        imported,
                        at: id,
                    });
                }
            }
            Record::Started { call } => {
                let open = self.open.as_mut();
                if let Some(started) = open.and_then(|open| open.started.get_mut(call)) {
                    *started = true;
                }
            }
            Record::Result {
                call,
                result,
                files,
            } => {
                self.files.add(files);
                let Some(open) = &mut self.open else { return };
                if let Some(slot) = open.results.get_mut(call) {
                    *slot = Some(result);
                    open.at = id;
                }
                if open.results.iter().all(Option::is_some) {
                    self.close();
                }
            }
            Record::Setup(setup) => {
                self.setup = Some(setup);
                self.context = without_reasoning(&self.context);
                self.measured = None;
            }
            Record::Pin { model } => self.pin = model,
            // Read from the whole file instead.
            Record::Class { .. } => {}
            Record::Compacted { context, .. } => {
                self.close();
                self.context = context;
                self.measured = None;
            }
            Record::Repaired {
                keep,
                messages,
                context,
            } => {
                self.open = None;
                self.history.truncate(keep);
                let messages = messages.into_iter().map(|message| (id, message));
                self.history.extend(messages);
                self.context = context;
                self.measured = None;
            }
        }
    }

    /// Adds the results there are as one message, in the order of the calls.
    fn close(&mut self) {
        let Some(open) = self.open.take() else { return };
        let results: Vec<_> = open.results.into_iter().flatten().collect();
        if !results.is_empty() {
            self.push(open.at, Message::user(results));
        }
    }

    fn push(&mut self, id: Id, message: Message) {
        self.context.push(message.clone());
        self.history.push((id, message));
    }
}

const INTERRUPTED: &str =
    "the work was interrupted before this tool finished; its effects are unknown";
const NEVER_STARTED: &str = "the work was interrupted before this tool started; nothing was run";
const UNRECORDED: &str = "no result was recorded for this call; its effects are unknown";

fn failure(call_id: &str, text: &str) -> Content {
    Content::ToolResult {
        call_id: call_id.into(),
        output: text.into(),
        is_error: true,
    }
}

fn calls(message: &Message) -> Vec<String> {
    let id = |content: &Content| match content {
        Content::ToolCall { id, .. } => Some(id.clone()),
        _ => None,
    };
    let calls = message.content.iter().filter_map(id);
    calls.filter(|_| message.role == Role::Assistant).collect()
}

/// The call that a block answers.
fn answers(content: &Content) -> Option<&str> {
    match content {
        Content::ToolResult { call_id, .. } => Some(call_id),
        _ => None,
    }
}

/// Puts exactly one result per call, in order, straight after each answer that has calls. A
/// conversation that is already like that comes back unchanged.
fn heal(messages: &[Message]) -> Vec<Message> {
    let mut healed: Vec<Message> = Vec::with_capacity(messages.len());
    let mut fits = false;
    for (index, message) in messages.iter().enumerate() {
        if std::mem::take(&mut fits) {
            healed.push(message.clone());
            continue;
        }
        let mut rest = message.clone();
        rest.content.retain(|content| answers(content).is_none());
        if !rest.content.is_empty() {
            healed.push(rest);
        }
        let ids = calls(message);
        if ids.is_empty() {
            continue;
        }
        let later = &messages[index + 1..];
        fits = later.first().is_some_and(|next| {
            next.role == Role::User && next.content.iter().filter_map(answers).eq(&ids)
        });
        if !fits {
            let results = ids.iter().enumerate().map(|(position, id)| {
                // Some providers use the same identifiers in every answer, so an identifier
                // means this call only until another answer uses it.
                let own = later
                    .iter()
                    .take_while(|message| !calls(message).contains(id));
                let own = own.flat_map(|message| &message.content);
                let earlier = ids[..position].iter().filter(|other| *other == id).count();
                let mut own = own.filter(|content| answers(content) == Some(id));
                own.nth(earlier)
                    .cloned()
                    .unwrap_or_else(|| failure(id, UNRECORDED))
            });
            healed.push(Message::user(results.collect()));
        }
    }
    healed
}

/// How many messages both begin with.
fn same(one: &[Message], other: &[Message]) -> usize {
    let pairs = one.iter().zip(other);
    pairs.take_while(|(one, other)| one == other).count()
}

/// Signatures cover everything before them, so they are worthless once any of it has changed.
pub(crate) fn without_reasoning(messages: &[Message]) -> Vec<Message> {
    let mut messages = messages.to_vec();
    for message in &mut messages {
        let reasoning = |content: &Content| matches!(content, Content::Reasoning { .. });
        message.content.retain(|content| !reasoning(content));
    }
    messages.retain(|message| !message.content.is_empty());
    messages
}
