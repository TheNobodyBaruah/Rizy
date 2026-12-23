//! What a trace file holds. This is a public format: a change that an old reader or an old file
//! would notice needs a new [`VERSION`], a fixture and a published schema.

use crate::write::{now_ms, schema};
use harness_ai::{Message, StopReason, ToolSpec};
use harness_store::{ContentHash, DataClass, Id};
use schemars::{JsonSchema, schema_for};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// The version of the format that is written.
pub const VERSION: u32 = 1;

/// How much is recorded (FR-5.1).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub enum Level {
    /// Nothing.
    #[default]
    #[serde(rename = "off")]
    Off,
    /// Models, decisions, counts, times and tool names, but no content.
    #[serde(rename = "metadata")]
    Metadata,
    /// Also prompts, answers, reasoning, and tool arguments and results.
    #[serde(rename = "full")]
    Full,
    /// Also which artefacts were read and written.
    #[serde(rename = "full+artifacts")]
    FullArtifacts,
}

impl fmt::Display for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Off => "off",
            Self::Metadata => "metadata",
            Self::Full => "full",
            Self::FullArtifacts => "full+artifacts",
        })
    }
}

/// One line of a trace file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "line", rename_all = "snake_case")]
pub enum Line {
    /// The first line of every file.
    Segment(Segment),
    /// A step began. Without a [`Self::Step`] it never ended, because the process died.
    Started(Started),
    /// A step ended.
    Step(Box<Step>),
    /// A grader's verdict on a step.
    Graded(Graded),
}

/// A stretch of a session that was recorded at one level.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Segment {
    /// The format: `rizy.trace/1`.
    pub schema: String,
    /// The session.
    #[schemars(with = "String")]
    pub session_id: Id,
    /// The level.
    pub level: Level,
    /// Why it begins here. What came before may be missing on purpose.
    pub reason: String,
    /// When, in milliseconds since 1970.
    pub started_ms: i64,
}

/// The beginning of a step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Started {
    /// The step.
    #[schemars(with = "String")]
    pub step_id: Id,
    /// The step it follows from.
    #[schemars(with = "Option<String>")]
    pub parent_step_id: Option<Id>,
}

/// One request to a model and everything that followed from it before the next (FR-5.2).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Step {
    /// The format: `rizy.trace/1`.
    pub schema: String,
    /// Identifies the step here, in the session and in provenance.
    #[schemars(with = "String")]
    pub step_id: Id,
    /// The step before it, or the one that started this agent.
    #[schemars(with = "Option<String>")]
    pub parent_step_id: Option<Id>,
    /// The session.
    #[schemars(with = "String")]
    pub session_id: Id,
    /// `main`, or the first entry of the session's branch.
    pub branch: String,
    /// The campaign.
    pub campaign: Option<String>,
    /// Which turn of its run this is, from 1; 0 for a request outside of any turn.
    pub turn: u32,
    /// Who asked.
    pub agent: Agent,
    /// What this step repeats, if it is a replay.
    pub replayed: Option<Replayed>,
    /// How the model was chosen, or why none was.
    pub resolution: Option<Resolution>,
    /// Sampling parameters. Absent if no request was sent.
    pub params: Option<Params>,
    /// How it ended.
    pub result: Outcome,
    /// Why the model stopped.
    pub stop_reason: Option<StopReason>,
    /// Token counts as the provider reported them.
    pub usage: Option<Tokens>,
    /// What the request cost, in US dollars.
    pub usd: Option<f64>,
    /// How long it took.
    pub timing: Timing,
    /// The tool calls, in the order the model made them.
    pub tools: Vec<ToolRun>,
    /// Checks that ran during the step.
    pub verdicts: Vec<Judgement>,
    /// What the user was asked.
    pub approvals: Vec<Approval>,
    /// Retries, compactions and other events.
    pub events: Vec<Note>,
    /// How sensitive the session's data is.
    pub data_class: Option<DataClass>,
    /// The level in force. It says whether something absent did not happen or was not recorded.
    pub trace_level: Level,
    /// The conversation. Present from [`Level::Full`] on, and never below.
    pub content: Option<StepContent>,
    /// Present at [`Level::FullArtifacts`].
    pub artefacts: Option<Artefacts>,
}

/// An agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Agent {
    /// Identifies it.
    #[schemars(with = "String")]
    pub id: Id,
    /// Its role in a team.
    pub role: Option<String>,
    /// How many agents are above it.
    pub depth: u32,
}

/// Where a replay comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Replayed {
    /// How it is replayed.
    pub mode: Mode,
    /// The recorded session.
    #[schemars(with = "String")]
    pub session_id: Id,
    /// The last recorded step that was used.
    #[schemars(with = "String")]
    pub step_id: Id,
    /// The model that answered then.
    pub model: Option<String>,
}

/// The ways to replay a trajectory (FR-5.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The harness runs again on the recorded answers.
    Verify,
    /// A live model gets the same prompts.
    Rerun,
    /// The conversation goes on differently from a recorded step.
    Fork,
}

/// A routing decision.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Resolution {
    /// The stage.
    pub stage: String,
    /// What the model had to offer.
    pub required: Vec<String>,
    /// The model, if there is one.
    pub model: Option<String>,
    /// Who chose it.
    pub winning_scope: Option<String>,
    /// The policy rule that named it.
    pub winning_rule: Option<String>,
    /// The rule whose requirements applied, whoever chose the model.
    pub applied_rule: Option<String>,
    /// The scopes that came first and did not decide.
    pub considered: Vec<Considered>,
    /// The policy rules that did not apply.
    pub skipped: Vec<Skipped>,
    /// Why this model.
    pub reason: Option<String>,
    /// What was asked for, if something weaker was used.
    pub downgraded_from: Option<String>,
    /// Why no model may be used.
    pub refused: Option<String>,
}

/// A scope that did not decide.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Considered {
    /// The scope.
    pub scope: String,
    /// Why it did not decide.
    pub result: String,
}

/// A policy rule that did not apply.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Skipped {
    /// The rule.
    pub rule: String,
    /// Why it did not apply.
    pub reason: String,
}

/// Parameters of a request. Providers choose everything that is not here.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Params {
    /// Upper limit on generated tokens.
    pub max_output_tokens: u32,
}

/// How a step ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The model answered, and its tools ran.
    Answered,
    /// The user cancelled it.
    Cancelled,
    /// No model may be used, or a budget is spent.
    Refused,
    /// Something broke.
    Failed,
}

/// Token counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Tokens {
    /// Input that was not cached.
    #[serde(rename = "in")]
    pub input: u64,
    /// Output.
    #[serde(rename = "out")]
    pub output: u64,
    /// Input read from the provider's cache.
    pub cache_read: u64,
    /// Input written to the provider's cache.
    pub cache_write: u64,
}

/// Times on the wall clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Timing {
    /// When it began, in milliseconds since 1970.
    pub started_ms: i64,
    /// Until the answer began.
    pub first_token_ms: Option<u64>,
    /// Until the answer was complete.
    pub answered_ms: Option<u64>,
    /// Until the step ended, tools included.
    pub total_ms: u64,
}

/// One tool call, without its content.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolRun {
    /// The tool. Absent if the model asked for one that does not exist or never ran, since the
    /// name is then only something the model wrote.
    pub name: Option<String>,
    /// How it ended.
    pub exit: Exit,
    /// Whether it declared the job complete.
    pub finishes: bool,
    /// How long it ran.
    pub ms: Option<u64>,
    /// The sandbox it ran in.
    pub sandbox_tier: Option<String>,
}

/// How a tool call ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Exit {
    /// It worked.
    Ok,
    /// It ran and failed.
    Error,
    /// It was not run.
    #[default]
    NotRun,
}

/// A decision by the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Approval {
    /// The kind of action.
    pub action: String,
    /// The answer.
    pub granted: bool,
}

/// Something that happened, and when.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Note {
    /// Milliseconds since the step began; 0 for what happened before it.
    pub at_ms: u64,
    /// What.
    #[serde(flatten)]
    pub what: Happened,
}

/// What can happen besides answers and tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Happened {
    /// The provider was busy or could not be reached, and the request went out again.
    Retry {
        /// After this long.
        wait_ms: u64,
    },
    /// The provider said that the conversation is too long.
    Overflow,
    /// The conversation was shortened.
    Compaction {
        /// When.
        moment: String,
        /// Messages before.
        before: usize,
        /// Messages after.
        after: usize,
    },
    /// The conversation could not be shortened.
    CompactionFailed {
        /// When.
        moment: String,
    },
}

/// The content of a step. Large parts are hashes of what the trace's content store holds.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct StepContent {
    /// Messages from the user's side that arrived since the step before.
    #[schemars(with = "Vec<String>")]
    pub arrived: Vec<ContentHash>,
    /// The system prompt.
    #[schemars(with = "Option<String>")]
    pub system: Option<ContentHash>,
    /// The tools that were offered.
    #[schemars(with = "Option<String>")]
    pub offered_tools: Option<ContentHash>,
    /// The request's messages, in order.
    #[schemars(with = "Vec<String>")]
    pub messages: Vec<ContentHash>,
    /// The answer.
    pub response: Vec<Block>,
    /// The result of each tool call.
    #[schemars(with = "Vec<Option<String>>")]
    pub tool_results: Vec<Option<ContentHash>>,
    /// Error messages, which can quote the conversation.
    pub errors: Vec<String>,
}

/// One part of an answer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    /// Output.
    Output {
        /// The text.
        #[schemars(with = "String")]
        text: ContentHash,
    },
    /// Reasoning.
    Reasoning {
        /// The readable part.
        #[schemars(with = "String")]
        text: ContentHash,
        /// The provider's proof of it.
        signature: Signature,
    },
    /// A tool call.
    ToolCall {
        /// The provider's identifier for it.
        id: String,
        /// The tool.
        name: String,
        /// Its arguments.
        #[schemars(with = "String")]
        arguments: ContentHash,
    },
}

/// Data that only the model that issued it can read (FR-5.3).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Signature {
    /// The provider sent none.
    NotSent,
    /// Exactly what the provider sent. Never send it to another model or compare it with one.
    Opaque {
        /// The model that issued it.
        issuer: String,
        /// The data, byte for byte.
        data: String,
        /// Whether it is the reasoning itself, encrypted.
        encrypted: bool,
    },
}

/// Records of artefacts in the provenance manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Artefacts {
    /// Used.
    #[schemars(with = "Vec<String>")]
    pub read: Vec<ContentHash>,
    /// Made.
    #[schemars(with = "Vec<String>")]
    pub written: Vec<ContentHash>,
}

/// A verdict on a step, given during it or later (FR-5.6).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Graded {
    /// The format: `rizy.trace/1`.
    pub schema: String,
    /// The step.
    #[schemars(with = "String")]
    pub step_id: Id,
    /// Who judged it.
    pub grader: String,
    /// The grader's version.
    pub grader_version: String,
    /// When, in milliseconds since 1970.
    pub at_ms: i64,
    /// The verdict.
    #[serde(flatten)]
    pub judgement: Judgement,
}

impl Graded {
    /// A verdict given now.
    #[must_use]
    pub fn now(step: Id, grader: &str, grader_version: &str, judgement: Judgement) -> Self {
        Self {
            schema: schema(),
            step_id: step,
            grader: grader.into(),
            grader_version: grader_version.into(),
            at_ms: now_ms(),
            judgement,
        }
    }
}

/// What a grader says.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Judgement {
    /// A deterministic check.
    Oracle {
        /// The check.
        oracle: String,
        /// The check's version.
        version: String,
        /// Its result.
        pass: bool,
    },
    /// A score.
    Rubric {
        /// What was scored.
        rubric: String,
        /// The rubric's version.
        rubric_version: String,
        /// The score.
        score: f64,
        /// How many samples it is the mean of.
        sample_size: u32,
    },
    /// A person's opinion.
    Human {
        /// Whether they accept the step, if they say so.
        pass: Option<bool>,
        /// Their words.
        note: String,
    },
}

impl Step {
    /// Everything in the content store that the step refers to.
    pub(crate) fn references(&self) -> Vec<ContentHash> {
        let Some(content) = &self.content else {
            return Vec::new();
        };
        let mut found = [&content.arrived[..], &content.messages].concat();
        found.extend(content.system.iter().chain(&content.offered_tools));
        found.extend(content.tool_results.iter().flatten());
        found.extend(content.response.iter().map(|block| match block {
            Block::Output { text } | Block::Reasoning { text, .. } => *text,
            Block::ToolCall { arguments, .. } => *arguments,
        }));
        found
    }

    /// Whether the step holds what its level says and nothing beyond it.
    pub(crate) fn fits_level(&self) -> bool {
        self.trace_level > Level::Off
            && self.content.is_some() == (self.trace_level >= Level::Full)
            && self.artefacts.is_some() == (self.trace_level == Level::FullArtifacts)
    }
}

/// The published JSON Schemas, by file name in `docs/schemas/`: a line of a trace file, and the
/// two kinds of JSON in the content store. Everything else there is plain text.
#[must_use]
pub fn json_schemas() -> [(String, Value); 3] {
    let schemas = [
        ("json", schema_for!(Line)),
        ("message.json", schema_for!(Message)),
        ("tools.json", schema_for!(Vec<ToolSpec>)),
    ];
    schemas.map(|(name, schema)| (format!("rizy.trace-{VERSION}.{name}"), schema.to_value()))
}
