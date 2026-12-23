//! What is recorded, how it is stored and read, and what is refused (FR-5).

#![allow(clippy::unwrap_used, clippy::panic, missing_docs, reason = "tests")]

mod config;
mod grading;
mod keeping;
mod levels;
mod records;
mod schema;

use harness_ai::{Completion, Content, Message, Request, StopReason, Usage};
use harness_trace::{
    Agent, Begin, DataClass, Database, Id, Level, Outcome, Resolution, Step, ToolEnd, TraceConfig,
    Tracer, Traces,
};
use serde_json::{Value, json};
use std::{fs, path::Path};
use tempfile::TempDir;

/// A folder with everything that a test needs.
pub struct Rig {
    pub dir: TempDir,
    pub config: TraceConfig,
}

impl Rig {
    pub fn new(level: Level) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let config = TraceConfig {
            level,
            ..TraceConfig::off(dir.path())
        };
        Self { dir, config }
    }

    pub fn tracer(&self) -> Tracer {
        let tracer = Tracer::new(&self.config, Some("campaign-1".into())).unwrap();
        tracer.set_agent(agent(0));
        tracer
    }

    pub fn traces(&self) -> Traces {
        Traces::open(&self.config.root).unwrap()
    }

    pub fn index(&self) -> Database {
        Database::open(&self.dir.path().join("rizy.db")).unwrap()
    }
}

pub fn agent(depth: u32) -> Agent {
    Agent {
        id: Id::generate(),
        role: (depth > 0).then(|| "reviewer".into()),
        depth,
    }
}

pub fn begin(tracer: &Tracer, turn: u32) -> Id {
    begin_as(tracer, turn, Some(DataClass::Internal))
}

pub fn begin_as(tracer: &Tracer, turn: u32, data_class: Option<DataClass>) -> Id {
    let step = Id::generate();
    tracer
        .begin(Begin {
            step,
            turn,
            data_class,
            branch: None,
        })
        .unwrap();
    step
}

pub fn request(messages: &[Message]) -> Request {
    Request {
        model: "acme/large".parse().unwrap(),
        system: Some("Be exact.".into()),
        messages: messages.to_vec(),
        tools: Vec::new(),
        max_output_tokens: 1000,
    }
}

pub fn resolution(model: &str) -> Resolution {
    Resolution {
        stage: "plan".into(),
        required: vec!["tools".into()],
        model: Some(model.into()),
        winning_scope: Some("role".into()),
        winning_rule: None,
        applied_rule: None,
        considered: Vec::new(),
        skipped: Vec::new(),
        reason: Some("bound to the role".into()),
        downgraded_from: None,
        refused: None,
    }
}

pub fn answer(content: Vec<Content>) -> Completion {
    let calls = content
        .iter()
        .any(|block| matches!(block, Content::ToolCall { .. }));
    let stop_reason = if calls {
        StopReason::ToolUse
    } else {
        StopReason::EndTurn
    };
    let usage = Some(Usage {
        input: 10,
        output: 5,
        ..Usage::default()
    });
    Completion {
        content,
        stop_reason,
        usage,
        abort_reason: None,
    }
}

pub fn text(text: &str) -> Content {
    Content::Text { text: text.into() }
}

pub fn call(id: &str, arguments: Value) -> Content {
    Content::ToolCall {
        id: id.into(),
        name: "echo".into(),
        arguments,
    }
}

/// Records a whole step with one tool call, in which everything that could be content is `mark`.
pub fn record(tracer: &Tracer, turn: u32, mark: &str) -> Id {
    let prompt = Message::from(mark);
    tracer.arrived(&prompt);
    let step = begin(tracer, turn);
    tracer.resolved(|| resolution("acme/large"));
    let mut request = request(&[prompt]);
    request.system = Some(mark.into());
    tracer.requested(&request).unwrap();
    tracer.first_token();
    let arguments = json!({ "text": mark });
    tracer.answered(&answer(vec![text(mark), call("c1", arguments)]), 0.25);
    tracer.tool_started(0, "echo");
    tracer.tool_finished(
        0,
        ToolEnd {
            output: mark,
            ..ToolEnd::default()
        },
    );
    tracer.error(mark);
    tracer.finish(Outcome::Answered).unwrap();
    step
}

pub fn only(steps: Vec<Step>) -> Step {
    assert_eq!(steps.len(), 1);
    steps.into_iter().next().unwrap()
}

/// Every file below a folder.
pub fn files(folder: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let paths = entries.map(|entry| entry.unwrap().path());
    paths
        .flat_map(|path| {
            if path.is_dir() {
                files(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// Whether any file below a folder contains `needle`.
pub fn is_written(folder: &Path, needle: &str) -> bool {
    files(folder)
        .iter()
        .any(|file| String::from_utf8_lossy(&fs::read(file).unwrap()).contains(needle))
}
