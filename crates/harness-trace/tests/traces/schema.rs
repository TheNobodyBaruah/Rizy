//! The format is a public contract (FR-5.8).

use crate::{Rig, agent, answer, begin, call, record, request, resolution, text};
use harness_ai::{Content, Message, Opaque, ToolSpec};
use harness_trace::{
    Approval, Considered, ContentHash, DataClass, Graded, Happened, Id, Judgement, Level, Mode,
    Outcome, Replayed, Resolution, SegmentWriter, Skipped, ToolEnd, Tracer, Traces, VERSION,
    json_schemas,
};
use serde_json::{Value, json};
use std::{fs, path::Path};

/// Set this variable to write the published schemas of a new version.
const WRITE: &str = "RIZY_WRITE_SCHEMAS";

/// Comments may be improved without a new version.
fn without_comments(value: &Value) -> Value {
    match value {
        Value::Object(fields) => {
            let kept = fields
                .iter()
                .filter(|(name, value)| *name != "description" || !value.is_string());
            Value::Object(
                kept.map(|(name, value)| (name.clone(), without_comments(value)))
                    .collect(),
            )
        }
        Value::Array(items) => items.iter().map(without_comments).collect(),
        other => other.clone(),
    }
}

#[test]
fn the_published_schemas_match_the_types() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/schemas");
    for (name, schema) in json_schemas() {
        let file = folder.join(&name);
        if std::env::var_os(WRITE).is_some() {
            fs::create_dir_all(&folder).unwrap();
            let text = serde_json::to_string_pretty(&schema).unwrap() + "\n";
            fs::write(&file, text).unwrap();
        }
        let published = fs::read(&file).unwrap_or_default();
        let published: Value = serde_json::from_slice(&published).unwrap_or_default();
        assert!(
            without_comments(&published) == without_comments(&schema),
            "What is recorded has changed, but {name} is published and other programs rely on it. \
             Raise VERSION in crates/harness-trace/src/step.rs, keep reading the old format, add a \
             fixture, and run this test with {WRITE}=1 to publish the new version's files."
        );
    }
}

/// Writes a trace that uses as much of the format as possible.
fn write_fixture(folder: &Path) {
    let mut rig = Rig::new(Level::FullArtifacts);
    rig.config.root = folder.into();
    let of = Replayed {
        mode: Mode::Fork,
        session_id: Id::generate(),
        step_id: Id::generate(),
        model: Some("acme/small".into()),
    };
    let tracer = Tracer::for_replay(&rig.config, of).unwrap();
    let session = tracer.session().unwrap();
    tracer.happened(|| Happened::Compaction {
        moment: "before_prompt".into(),
        before: 9,
        after: 1,
    });
    tracer.happened(|| Happened::CompactionFailed {
        moment: "after_turn".into(),
    });
    let image = Content::Image {
        media_type: "image/png".into(),
        data: "aGk=".into(),
    };
    let prompt = Message::user(vec![text("How many are there?"), image]);
    tracer.arrived(&prompt);
    let step = begin(&tracer, 1);
    tracer.resolved(|| Resolution {
        considered: vec![Considered {
            scope: "per_call".into(),
            result: "unset".into(),
        }],
        skipped: vec![Skipped {
            rule: "structural".into(),
            reason: "another stage".into(),
        }],
        winning_rule: Some("plan".into()),
        applied_rule: Some("plan".into()),
        downgraded_from: Some("acme/huge".into()),
        ..resolution("acme/large")
    });
    let mut request = request(&[prompt]);
    let input_schema = json!({"type": "object"});
    let (name, description) = ("echo".into(), "Repeats.".into());
    request.tools = vec![ToolSpec {
        name,
        description,
        input_schema,
    }];
    tracer.requested(&request).unwrap();
    tracer.happened(|| Happened::Retry { wait_ms: 1000 });
    tracer.happened(|| Happened::Overflow);
    tracer.first_token();
    let opaque = Opaque {
        issuer: "acme/large".parse().unwrap(),
        data: "c2ln".into(),
        encrypted: false,
    };
    let reasoning = Content::Reasoning {
        text: "hm".into(),
        opaque: Some(opaque),
    };
    let said = vec![
        reasoning,
        text("I will count."),
        call("c1", json!({"n": 1})),
    ];
    tracer.answered(&answer(said), 0.25);
    tracer.tool_started(0, "echo");
    let made = [ContentHash::of(b"made")];
    tracer.tool_finished(
        0,
        ToolEnd {
            output: "1",
            written: &made,
            sandbox_tier: None,
            ..ToolEnd::default()
        },
    );
    tracer.finish(Outcome::Answered).unwrap();
    record(&tracer, 2, "more");
    begin(&tracer, 3);
    let traces = rig.traces();
    // Nothing fills these in yet.
    let mut full = traces.steps(session).unwrap().remove(0);
    let first = full.step_id;
    (full.step_id, full.parent_step_id) = (Id::generate(), Some(first));
    full.campaign = Some("campaign-1".into());
    full.agent = agent(1);
    full.result = Outcome::Refused;
    full.resolution = full.resolution.map(|resolution| Resolution {
        model: None,
        refused: Some("the budget is spent".into()),
        ..resolution
    });
    full.tools[0].sandbox_tier = Some("microvm".into());
    full.approvals = vec![Approval {
        action: "network".into(),
        granted: false,
    }];
    full.verdicts = vec![Judgement::Oracle {
        oracle: "balance".into(),
        version: "2.1".into(),
        pass: false,
    }];
    full.artefacts.as_mut().unwrap().read = vec![ContentHash::of(b"read")];
    full.content.as_mut().unwrap().errors = vec!["it broke".into()];
    let level = Level::FullArtifacts;
    let mut writer = SegmentWriter::create(&traces, session, level, "by hand").unwrap();
    writer.start(full.step_id, full.parent_step_id).unwrap();
    writer.finish(&full).unwrap();
    let oracle = Judgement::Oracle {
        oracle: "count".into(),
        version: "1".into(),
        pass: true,
    };
    let (rubric, rubric_version) = ("clarity".into(), "3".into());
    let rubric = Judgement::Rubric {
        rubric,
        rubric_version,
        score: 0.5,
        sample_size: 20,
    };
    let human = Judgement::Human {
        pass: None,
        note: "Good.".into(),
    };
    for judgement in [oracle, rubric, human] {
        traces
            .grade(session, &Graded::now(step, "grader", "1", judgement))
            .unwrap();
    }
    // It is only for pruning, and git would keep an empty file for nothing.
    fs::remove_file(folder.join("lock")).unwrap();
}

#[test]
fn traces_of_every_version_can_be_read() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let newest = fixtures.join(format!("v{VERSION}"));
    if std::env::var_os(WRITE).is_some() && !newest.exists() {
        write_fixture(&newest);
    }
    let mut versions = 0;
    for entry in fs::read_dir(fixtures).unwrap() {
        let folder = entry.unwrap().path();
        let traces = Traces::open(&folder).unwrap();
        let session = fs::read_dir(&folder)
            .unwrap()
            .find_map(|entry| entry.unwrap().file_name().to_string_lossy().parse().ok());
        let session = session.unwrap();
        let steps = traces.steps(session).unwrap();
        assert_eq!(steps.len(), 3, "{}", folder.display());
        let step = &steps[0];
        let replayed = step.replayed.as_ref().unwrap();
        assert_eq!(replayed.mode, Mode::Fork);
        assert_eq!(replayed.model.as_deref(), Some("acme/small"));
        assert_eq!(step.data_class, Some(DataClass::Internal));
        let resolution = step.resolution.as_ref().unwrap();
        assert_eq!(resolution.considered[0].scope, "per_call");
        assert_eq!(resolution.skipped[0].rule, "structural");
        assert_eq!(resolution.downgraded_from.as_deref(), Some("acme/huge"));
        assert_eq!((step.events.len(), step.usage.unwrap().output), (4, 5));
        let full = &steps[2];
        assert_eq!(full.parent_step_id, Some(step.step_id));
        assert_eq!((full.agent.depth, full.result), (1, Outcome::Refused));
        assert_eq!(full.tools[0].sandbox_tier.as_deref(), Some("microvm"));
        assert_eq!((full.approvals.len(), full.verdicts.len()), (1, 1));
        let refused = full.resolution.as_ref().unwrap().refused.as_deref();
        assert_eq!(refused, Some("the budget is spent"));
        assert_eq!(full.artefacts.as_ref().unwrap().read.len(), 1);
        assert_eq!(full.content.as_ref().unwrap().errors, ["it broke"]);
        let content = step.content.as_ref().unwrap();
        let sent = traces.messages(&content.messages).unwrap();
        assert_eq!((sent.len(), sent[0].content.len()), (1, 2));
        assert_eq!(traces.messages(&content.arrived).unwrap().len(), 1);
        let (system, tools) = traces.setup(step).unwrap();
        assert_eq!((system.as_deref(), tools.len()), (Some("Be exact."), 1));
        assert_eq!(traces.answer(step).unwrap().unwrap().content.len(), 3);
        assert_eq!(traces.tool_results(step).unwrap(), [Some("1".into())]);
        assert_eq!(traces.verdicts(session).unwrap().len(), 3);
        assert_eq!(traces.unfinished(session).unwrap().len(), 1);
        versions += 1;
    }
    assert_eq!(versions, VERSION);
}
