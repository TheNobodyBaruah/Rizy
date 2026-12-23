use crate::{Rig, begin, files, is_written, only, record, request};
use harness_ai::Message;
use harness_trace::{
    Happened, Level, Line, Outcome, SegmentWriter, StepContent, TraceError, Tracer,
};

const MARK: &str = "zebra-crossing";

#[test]
fn off_creates_no_file() {
    let rig = Rig::new(Level::Off);
    let tracer = rig.tracer();
    record(&tracer, 1, MARK);
    record(&tracer.beside(), 0, MARK);
    assert!(!rig.config.root.exists());
    assert!(files(rig.dir.path()).is_empty());
    assert!(!tracer.is_recording());
    // Nothing is kept for later either.
    tracer.happened(|| Happened::Overflow);
    tracer.set_level(Level::Full);
    record(&tracer, 2, "later");
    let step = only(rig.traces().steps(tracer.session().unwrap()).unwrap());
    assert!(step.events.is_empty());
    assert_eq!(step.content.unwrap().arrived.len(), 1);
    assert!(!is_written(&rig.config.root, MARK));
}

#[test]
fn a_tracer_that_never_records_allocates_nothing() {
    // It holds nothing at all, so there is nothing that could.
    let tracer = Tracer::off();
    assert!(format!("{tracer:?}").contains("None"));
    record(&tracer, 1, MARK);
    assert!(tracer.session().is_none());
    let beside = Rig::new(Level::Off).tracer().beside();
    assert!(beside.session().is_none());
}

#[test]
fn metadata_holds_no_content() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    record(&tracer, 1, MARK);
    let (traces, index) = (rig.traces(), rig.index());
    traces.refresh_index(&index).unwrap();
    assert!(!is_written(rig.dir.path(), MARK));
    let step = only(traces.steps(tracer.session().unwrap()).unwrap());
    assert_eq!(step.content, None);
    assert_eq!(step.tools[0].name.as_deref(), Some("echo"));
    assert_eq!(step.usage.unwrap().output, 5);
    assert_eq!(
        step.resolution.unwrap().model.as_deref(),
        Some("acme/large")
    );
    // The same test does find it at the next level.
    tracer.set_level(Level::Full);
    record(&tracer, 2, MARK);
    assert!(is_written(rig.dir.path(), MARK));
}

#[test]
fn a_step_with_more_or_less_than_its_level_is_not_written() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    record(&tracer, 1, MARK);
    let (traces, session) = (rig.traces(), tracer.session().unwrap());
    let full = only(traces.steps(session).unwrap());
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    let mut step = full.clone();
    step.trace_level = Level::Metadata;
    assert!(matches!(
        writer.finish(&step),
        Err(TraceError::WrongLevel(_))
    ));
    assert!(matches!(
        writer.finish(&full),
        Err(TraceError::WrongLevel(_))
    ));
    step.content = None;
    writer.finish(&step).unwrap();
    let mut writer = SegmentWriter::create(&traces, session, Level::Full, "test").unwrap();
    step.trace_level = Level::Full;
    assert!(matches!(
        writer.finish(&step),
        Err(TraceError::WrongLevel(_))
    ));
    step.content = Some(StepContent::default());
    writer.finish(&step).unwrap();
}

#[test]
fn raising_the_level_starts_a_segment_that_says_why() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    record(&tracer, 1, MARK);
    tracer.set_level(Level::Full);
    record(&tracer, 2, "later");
    let mut segments = Vec::new();
    let mut levels = Vec::new();
    let traces = rig.traces();
    let session = tracer.session().unwrap();
    traces
        .lines(session, |line| match line {
            Line::Segment(segment) => segments.push((segment.level, segment.reason)),
            Line::Step(step) => levels.push(step.trace_level),
            _ => {}
        })
        .unwrap();
    assert_eq!(
        segments,
        [
            (Level::Metadata, "recording began".into()),
            (Level::Full, "the level changed from metadata".into()),
        ]
    );
    assert_eq!(levels, [Level::Metadata, Level::Full]);
    assert!(
        !is_written(&rig.config.root, MARK),
        "nothing is added afterwards"
    );
    let steps = traces.steps(session).unwrap();
    assert_eq!(steps[1].parent_step_id, Some(steps[0].step_id));
}

#[test]
fn a_step_ends_at_the_level_it_began_with() {
    for (from, to) in [
        (Level::Full, Level::Off),
        (Level::Full, Level::Metadata),
        (Level::Metadata, Level::Full),
    ] {
        let rig = Rig::new(from);
        let tracer = rig.tracer();
        let outer = begin(&tracer, 1);
        tracer.set_level(to);
        // A summary is made meanwhile.
        let side = tracer.beside();
        begin(&side, 0);
        side.finish(Outcome::Answered).unwrap();
        tracer.requested(&request(&[Message::from("go")])).unwrap();
        tracer.finish(Outcome::Answered).unwrap();
        let (traces, session) = (rig.traces(), tracer.session().unwrap());
        assert!(traces.unfinished(session).unwrap().is_empty());
        let steps = traces.steps(session).unwrap();
        let step = steps.iter().find(|step| step.step_id == outer).unwrap();
        assert_eq!(
            (step.trace_level, step.content.is_some()),
            (from, from == Level::Full)
        );
        assert_eq!(steps.len(), if to == Level::Off { 1 } else { 2 });
    }
}

#[test]
fn artefacts_are_recorded_only_at_the_highest_level() {
    let hash = harness_trace::ContentHash::of(b"made");
    for level in [Level::Full, Level::FullArtifacts] {
        let rig = Rig::new(level);
        let tracer = rig.tracer();
        begin(&tracer, 1);
        tracer.answered(
            &crate::answer(vec![crate::call("c", serde_json::json!({}))]),
            0.0,
        );
        tracer.tool_started(0, "echo");
        let end = harness_trace::ToolEnd {
            written: &[hash],
            sandbox_tier: None,
            ..Default::default()
        };
        tracer.tool_finished(0, end);
        tracer.finish(Outcome::Answered).unwrap();
        let step = only(rig.traces().steps(tracer.session().unwrap()).unwrap());
        let written = step.artefacts.map(|artefacts| artefacts.written);
        assert_eq!(written, (level == Level::FullArtifacts).then(|| vec![hash]));
    }
}
