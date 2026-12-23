use crate::{Rig, answer, begin, begin_as, call, files, is_written, record, request, text};
use harness_ai::Message;
use harness_trace::{
    ContentHash, DataClass, Id, Level, Line, Outcome, SegmentWriter, StepFilter, ToolEnd,
    TraceConfig, TraceError, Traces,
};
use serde_json::json;
use std::{fs, thread, time::Duration};

const KEY: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
const DAY: i64 = 24 * 60 * 60 * 1000;

#[test]
fn credentials_are_never_written() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    record(&tracer, 1, &format!("use {KEY} please"));
    begin(&tracer, 2);
    let arguments = json!({
        "password": "hunter2-a", "deep": [{ "My_Api_Key": ["hunter2-b"] }],
        "body": "{\"token\": \"hunter2-c \\\" hunter2-d\"}", "tokens": 7,
    });
    tracer.answered(&answer(vec![call("c", arguments)]), 0.0);
    let output = "password=hunter2-e;\nAuthorization: Bearer hunter2-f\n\
        DB_PASSWORD='hunter2-g h' api-key: hunter2-h, token: [\"hunter2-i\"] tokens: 12";
    tracer.tool_finished(
        0,
        ToolEnd {
            output,
            ..ToolEnd::default()
        },
    );
    tracer.finish(Outcome::Answered).unwrap();
    assert!(!is_written(&rig.config.root, KEY));
    assert!(!is_written(&rig.config.root, "hunter2"));
    // Only the secrets are missing.
    let traces = rig.traces();
    let step = traces
        .steps(tracer.session().unwrap())
        .unwrap()
        .pop()
        .unwrap();
    let results = traces.tool_results(&step).unwrap();
    assert!(results[0].as_ref().unwrap().contains("tokens: 12"));
    assert!(is_written(&rig.config.root, "\"tokens\":7"));

    // Replays depend on this: what is clean stays as it is.
    let clean = results[0].clone().unwrap();
    begin(&tracer, 3);
    let arguments = json!({ "text": clean, "password": "[REDACTED]" });
    tracer.answered(&answer(vec![call("c", arguments.clone())]), 0.0);
    tracer.finish(Outcome::Answered).unwrap();
    let step = traces
        .steps(tracer.session().unwrap())
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        traces.answer(&step).unwrap().unwrap().content,
        [call("c", arguments)]
    );
}

#[tokio::test]
async fn an_export_refuses_data_above_its_class_and_names_the_step() {
    let mut rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let mut steps = Vec::new();
    for class in [Some(DataClass::Public), Some(DataClass::Proprietary), None] {
        steps.push(begin_as(&tracer, 1, class));
        tracer.finish(Outcome::Answered).unwrap();
    }
    let (traces, index) = (rig.traces(), rig.index());
    let target = harness_store::ContentStore::open(&rig.dir.path().join("exports")).unwrap();
    let all = StepFilter::default();
    let export = |config: &TraceConfig, filter: &StepFilter, class| {
        traces.export(config, &index, filter, class, &target)
    };
    let refused = export(&rig.config, &all, DataClass::Public);
    assert!(matches!(refused, Err(TraceError::TooSensitive { step, .. }) if step == steps[1]));
    let refused = export(&rig.config, &all, DataClass::Proprietary);
    assert!(matches!(refused, Err(TraceError::ExportNotAllowed { .. })));
    // Data without a class could be anything.
    let nameless = rig.tracer();
    let step = begin_as(&nameless, 1, None);
    nameless.finish(Outcome::Answered).unwrap();
    let session = nameless.session();
    let alone = StepFilter {
        session,
        ..StepFilter::default()
    };
    let refused = export(&rig.config, &alone, DataClass::Internal);
    assert!(matches!(refused, Err(TraceError::TooSensitive { step: named, .. }) if named == step));
    assert!(target.list().unwrap().is_empty());
    let public = StepFilter {
        at_most: Some(DataClass::Internal),
        ..StepFilter::default()
    };
    export(&rig.config, &public, DataClass::Public).unwrap();
    assert_eq!(traces.find(&index, &public).unwrap().count(), 1);
    rig.config.export_class = DataClass::Proprietary;
    let hash = export(&rig.config, &all, DataClass::Proprietary).unwrap();
    let sql = "SELECT count(*) AS n FROM steps";
    let rows = harness_store::query(&target, &[("steps", hash)], sql).await;
    assert_eq!(rows.unwrap(), [json!({"n": 4})]);
}

/// Peak memory cannot be seen here, so this checks what an export is: a pass over an iterator
/// that reads one step at a time.
#[tokio::test]
async fn ten_thousand_steps_are_exported() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    record(&tracer, 1, "x");
    let (traces, session) = (rig.traces(), tracer.session().unwrap());
    let mut step = traces.steps(session).unwrap().pop().unwrap();
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    for turn in 2..=10_000 {
        let id = Id::generate();
        writer.start(id, Some(step.step_id)).unwrap();
        (step.parent_step_id, step.step_id, step.turn) = (Some(step.step_id), id, turn);
        writer.finish(&step).unwrap();
    }
    let index = rig.index();
    let target = harness_store::ContentStore::open(&rig.dir.path().join("exports")).unwrap();
    let all = StepFilter::default();
    let hash = traces
        .export(&rig.config, &index, &all, DataClass::Internal, &target)
        .unwrap();
    let sql = "SELECT count(*) AS n, sum(turn) AS turns, sum(usd) AS usd FROM steps";
    let rows = harness_store::query(&target, &[("steps", hash)], sql)
        .await
        .unwrap();
    assert_eq!(
        rows,
        [json!({"n": 10_000, "turns": 50_005_000, "usd": 2500.0})]
    );
}

/// Three sessions of one step each, begun one, two and three days after 1970.
fn three(rig: &Rig) -> [Id; 3] {
    [1, 2, 3].map(|day| {
        let tracer = rig.tracer();
        record(&tracer, 1, &format!("day {day} {}", "x".repeat(10_000)));
        let session = tracer.session().unwrap();
        let file = files(&rig.config.root.join(session.to_string()))
            .pop()
            .unwrap();
        drop(tracer);
        let lines = fs::read_to_string(&file).unwrap();
        let (first, rest) = lines.split_once('\n').unwrap();
        let Line::Segment(mut segment) = serde_json::from_str(first).unwrap() else {
            panic!()
        };
        segment.started_ms = day * DAY;
        let first = serde_json::to_string(&Line::Segment(segment)).unwrap();
        fs::write(&file, format!("{first}\n{rest}")).unwrap();
        session
    })
}

fn left(traces: &Traces, sessions: [Id; 3]) -> [bool; 3] {
    sessions.map(|session| !traces.steps(session).unwrap().is_empty())
}

#[test]
fn old_traces_go_and_the_log_says_so() {
    let mut rig = Rig::new(Level::Full);
    let sessions = three(&rig);
    let (traces, audit) = (rig.traces(), rig.index());
    rig.config.retain_days = 1;
    let gone = traces.prune(&rig.config, 3 * DAY + 1, &audit).unwrap();
    assert_eq!(left(&traces, sessions), [false, false, true]);
    assert_eq!(gone.len(), 2);
    assert_eq!(gone[0].reason, "older than 1 days");
    assert_eq!(audit.audit_log().unwrap().len(), 2);
    assert!(is_written(&rig.config.root, "day 3"));
    assert!(!is_written(&rig.config.root, "day 1"));
    traces.refresh_index(&audit).unwrap();
    assert_eq!(audit.indexed_files().unwrap().len(), 1);
}

#[test]
fn beyond_the_size_limit_the_oldest_go_first() {
    let mut rig = Rig::new(Level::Full);
    let sessions = three(&rig);
    let (traces, audit) = (rig.traces(), rig.index());
    let size: u64 = files(&rig.config.root)
        .iter()
        .map(|f| f.metadata().unwrap().len())
        .sum();
    rig.config.retain_max_gb = size as f64 / 1e9;
    assert!(traces.prune(&rig.config, 0, &audit).unwrap().is_empty());
    rig.config.retain_max_gb = size as f64 * 0.8 / 1e9;
    let gone = traces.prune(&rig.config, 0, &audit).unwrap();
    assert_eq!(left(&traces, sessions), [false, true, true]);
    assert!(gone[0].reason.starts_with("more than"));
    let log = format!("{:?}", audit.audit_log().unwrap());
    assert!(log.contains(&sessions[0].to_string()) && log.contains("deleted a trace"));
    assert_eq!(gone.len(), 1);
}

#[test]
fn a_held_or_recording_session_is_not_deleted() {
    let mut rig = Rig::new(Level::Full);
    let sessions = three(&rig);
    let (traces, audit) = (rig.traces(), rig.index());
    let hold = traces.hold(sessions[0]).unwrap();
    let tracer = rig.tracer();
    record(&tracer, 1, "now");
    (rig.config.retain_days, rig.config.retain_max_gb) = (0, 0.0);
    traces.prune(&rig.config, i64::MAX, &audit).unwrap();
    assert_eq!(left(&traces, sessions), [true, false, false]);
    assert_eq!(traces.steps(tracer.session().unwrap()).unwrap().len(), 1);
    assert!(
        is_written(&rig.config.root, "day 1"),
        "its content is still there"
    );
    let refused = traces.forget(sessions[0], &audit);
    assert!(matches!(refused, Err(TraceError::InUse(_))));
    drop(hold);
    assert_eq!(traces.forget(sessions[0], &audit).unwrap().len(), 1);
    assert!(!is_written(&rig.config.root, "day 1"));
    assert!(traces.hold(sessions[0]).is_err());
    // What the live session stored is still known to be there.
    begin(&tracer, 2);
    tracer.requested(&request(&[Message::from("now")])).unwrap();
    tracer.answered(&answer(vec![text("ok")]), 0.0);
    tracer.finish(Outcome::Answered).unwrap();
    let step = traces
        .steps(tracer.session().unwrap())
        .unwrap()
        .pop()
        .unwrap();
    traces.messages(&step.content.unwrap().messages).unwrap();
}

#[test]
fn content_of_an_abandoned_step_is_stored_again() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let ask = |tracer: &harness_trace::Tracer| {
        tracer
            .requested(&request(&[Message::from("hello")]))
            .unwrap()
    };
    begin(&tracer, 1);
    ask(&tracer);
    begin(&tracer, 1); // The run was dropped, and another began.
    tracer.finish(Outcome::Failed).unwrap();
    let traces = rig.traces();
    traces.prune(&rig.config, 0, &rig.index()).unwrap();
    assert!(!is_written(&rig.config.root.join("content"), "hello"));
    begin(&tracer, 1);
    ask(&tracer);
    tracer.finish(Outcome::Failed).unwrap();
    let step = traces
        .steps(tracer.session().unwrap())
        .unwrap()
        .pop()
        .unwrap();
    let messages: Vec<ContentHash> = step.content.unwrap().messages;
    assert_eq!(
        traces.messages(&messages).unwrap(),
        [Message::from("hello")]
    );
}

#[test]
fn nothing_is_deleted_while_a_step_is_recorded() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    begin(&tracer, 1);
    let pruned = rig.traces().prune(&rig.config, i64::MAX, &rig.index());
    assert!(matches!(pruned, Err(TraceError::Busy)), "{pruned:?}");
}

#[test]
fn a_hold_waits_for_a_deletion_to_end() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    record(&tracer, 1, "x");
    let (traces, session) = (rig.traces(), tracer.session().unwrap());
    let root = fs::File::options()
        .append(true)
        .open(rig.config.root.join("lock"))
        .unwrap();
    root.lock().unwrap();
    let taken = thread::spawn(move || traces.hold(session).unwrap());
    thread::sleep(Duration::from_millis(100));
    assert!(!taken.is_finished());
    root.unlock().unwrap();
    taken.join().unwrap();
}

#[test]
fn everything_stays_inside_the_trace_root() {
    let rig = Rig::new(Level::FullArtifacts);
    record(&rig.tracer(), 1, "x");
    let outside: Vec<_> = files(rig.dir.path())
        .into_iter()
        .filter(|file| !file.starts_with(&rig.config.root))
        .collect();
    assert!(outside.is_empty(), "{outside:?}");
}

#[test]
fn content_of_a_deleted_segment_is_stored_again() {
    let mut rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let messages = [Message::from("hello")];
    begin(&tracer, 1);
    tracer.requested(&request(&messages)).unwrap();
    tracer.finish(Outcome::Answered).unwrap();
    // The session goes on in another segment, and the first one becomes too old.
    tracer.set_level(Level::FullArtifacts);
    begin(&tracer, 2);
    tracer.finish(Outcome::Failed).unwrap();
    rig.config.retain_days = 0;
    let gone = rig.traces().prune(&rig.config, i64::MAX, &rig.index());
    assert_eq!(gone.unwrap().len(), 1);
    begin(&tracer, 3);
    tracer.requested(&request(&messages)).unwrap();
    tracer.finish(Outcome::Answered).unwrap();
    let traces = rig.traces();
    let steps = traces.steps(tracer.session().unwrap()).unwrap();
    let content = steps[1].content.as_ref().unwrap();
    assert_eq!(traces.messages(&content.messages).unwrap(), messages);
}
