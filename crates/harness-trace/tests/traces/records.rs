use crate::{Rig, agent, answer, begin, call, only, record, request, resolution, text};
use harness_ai::{Completion, Content, Message, Opaque, StopReason, Usage, compile};
use harness_trace::{
    Considered, Exit, Happened, Id, Level, Line, Outcome, SegmentWriter, Skipped, StepFilter,
    ToolEnd, TraceError,
};
use serde_json::json;
use std::{collections::HashSet, fs, io::Write};

#[test]
fn a_step_comes_back_unchanged() {
    let rig = Rig::new(Level::FullArtifacts);
    let tracer = rig.tracer();
    tracer.happened(|| Happened::Compaction {
        moment: "after_turn".into(),
        before: 9,
        after: 2,
    });
    let prompt = Message::from("How large is it?");
    tracer.arrived(&prompt);
    begin(&tracer, 1);
    tracer.resolved(|| harness_trace::Resolution {
        considered: vec![Considered {
            scope: "per_call".into(),
            result: "unset".into(),
        }],
        skipped: vec![Skipped {
            rule: "structural".into(),
            reason: "other stage".into(),
        }],
        ..resolution("acme/large")
    });
    let mut sent = request(std::slice::from_ref(&prompt));
    sent.tools = vec![harness_ai::ToolSpec {
        name: "echo".into(),
        description: "Repeats.".into(),
        input_schema: json!({"type": "object", "properties": {"token": {"type": "string"}}}),
    }];
    tracer.requested(&sent).unwrap();
    tracer.happened(|| Happened::Retry { wait_ms: 1000 });
    tracer.first_token();
    let opaque = Opaque {
        issuer: "acme/large".parse().unwrap(),
        data: "c2ln\u{0} \n==".into(),
        encrypted: true,
    };
    let said = Completion {
        content: vec![
            Content::Reasoning {
                text: "hm".into(),
                opaque: Some(opaque),
            },
            Content::Reasoning {
                text: "so".into(),
                opaque: None,
            },
            text("Let me see."),
            call("a", json!({"n": 1.5})),
            call("b", json!("not json")),
        ],
        stop_reason: StopReason::ToolUse,
        usage: Some(Usage {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
        }),
        abort_reason: None,
    };
    tracer.answered(&said, 0.5);
    tracer.tool_finished(
        1,
        ToolEnd {
            output: "invalid",
            is_error: true,
            ..ToolEnd::default()
        },
    );
    tracer.tool_started(0, "echo");
    tracer.tool_finished(
        0,
        ToolEnd {
            output: "1.5",
            finishes: true,
            ..ToolEnd::default()
        },
    );
    tracer.finish(Outcome::Answered).unwrap();

    let traces = rig.traces();
    let step = only(traces.steps(tracer.session().unwrap()).unwrap());
    let line = serde_json::to_string(&Line::Step(Box::new(step.clone()))).unwrap();
    assert_eq!(
        serde_json::from_str::<Line>(&line).unwrap(),
        Line::Step(Box::new(step.clone()))
    );
    // Signatures arrive byte for byte, and none is not an empty one.
    assert_eq!(traces.answer(&step).unwrap(), Some(said));
    let content = step.content.as_ref().unwrap();
    assert_eq!(
        traces.messages(&content.arrived).unwrap(),
        std::slice::from_ref(&prompt)
    );
    assert_eq!(traces.messages(&content.messages).unwrap(), [prompt]);
    assert_eq!(traces.setup(&step).unwrap(), (sent.system, sent.tools));
    let results = traces.tool_results(&step).unwrap();
    assert_eq!(results, [Some("1.5".into()), Some("invalid".into())]);
    let tools: Vec<_> = step
        .tools
        .iter()
        .map(|t| (t.name.as_deref(), t.exit, t.finishes))
        .collect();
    assert_eq!(
        tools,
        [(Some("echo"), Exit::Ok, true), (None, Exit::NotRun, false)]
    );
    assert_eq!(step.events.len(), 2);
    assert!(step.timing.first_token_ms.is_some() && step.timing.answered_ms.is_some());
    assert_eq!(
        (step.usd, step.campaign.as_deref()),
        (Some(0.5), Some("campaign-1"))
    );
}

#[test]
fn a_repeated_call_identifier_does_not_mix_up_results() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    begin(&tracer, 1);
    tracer.answered(&answer(vec![call("x", json!(1)), call("x", json!(2))]), 0.0);
    tracer.tool_started(0, "echo");
    tracer.tool_started(1, "echo");
    tracer.tool_finished(
        1,
        ToolEnd {
            output: "second",
            ..ToolEnd::default()
        },
    );
    tracer.tool_finished(
        0,
        ToolEnd {
            output: "first",
            ..ToolEnd::default()
        },
    );
    tracer.finish(Outcome::Answered).unwrap();
    let traces = rig.traces();
    let step = only(traces.steps(tracer.session().unwrap()).unwrap());
    let results = traces.tool_results(&step).unwrap();
    assert_eq!(results, [Some("first".into()), Some("second".into())]);
}

#[test]
fn a_step_without_its_parent_is_refused() {
    let rig = Rig::new(Level::Metadata);
    let (traces, session, nobody) = (rig.traces(), Id::generate(), Id::generate());
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    let refused = writer.start(Id::generate(), Some(nobody));
    assert!(matches!(refused, Err(TraceError::UnknownParent { parent, .. }) if parent == nobody));
    let first = Id::generate();
    writer.start(first, None).unwrap();
    writer.start(Id::generate(), Some(first)).unwrap();
    // The parent may be in an earlier segment.
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    writer.start(Id::generate(), Some(first)).unwrap();
}

#[test]
fn a_subagent_step_names_its_parent_and_depth() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let outer = begin(&tracer, 1);
    let child = tracer.child();
    child.set_agent(agent(1));
    // Continuing a stored session is for the main agent only.
    child.resume(Id::generate(), "main", None);
    let inner = [record(&child, 1, "x"), record(&child, 2, "y")];
    tracer.finish(Outcome::Answered).unwrap();
    let next = record(&tracer, 2, "z");
    let steps = rig.traces().steps(tracer.session().unwrap()).unwrap();
    let find = |id: Id| steps.iter().find(|step| step.step_id == id).unwrap();
    assert_eq!(find(inner[0]).parent_step_id, Some(outer));
    assert_eq!(find(inner[1]).parent_step_id, Some(inner[0]));
    assert_eq!(find(next).parent_step_id, Some(outer));
    assert_eq!(
        (find(inner[0]).agent.depth, find(outer).agent.depth),
        (1, 0)
    );
    assert_eq!(find(inner[0]).agent.role.as_deref(), Some("reviewer"));
    let different: HashSet<_> = steps.iter().map(|step| step.step_id).collect();
    assert_eq!(different.len(), 4);
}

#[test]
fn a_stripped_signature_stays_in_the_trace() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let signature = "EqQBCkYIBxgCKkD+/= \u{e9}";
    let reasoning = Content::Reasoning {
        text: "secretly".into(),
        opaque: Some(Opaque {
            issuer: "acme/large".parse().unwrap(),
            data: signature.into(),
            encrypted: false,
        }),
    };
    begin(&tracer, 1);
    tracer.answered(&answer(vec![reasoning.clone(), text("ok")]), 0.0);
    tracer.finish(Outcome::Answered).unwrap();
    let mut said = Message::user(vec![reasoning.clone(), text("ok")]);
    said.role = harness_ai::Role::Assistant;
    said.model = Some("acme/large".parse().unwrap());
    let messages = [Message::from("go"), said, Message::from("on")];
    let mut next = request(&messages);
    next.model = "other/model".parse().unwrap();
    begin(&tracer, 2);
    tracer.requested(&next).unwrap();
    tracer.finish(Outcome::Failed).unwrap();

    // What leaves for another model, and what stays.
    let wire = compile(&next.messages, &next.model);
    assert!(!format!("{wire:?}").contains(signature));
    let traces = rig.traces();
    let steps = traces.steps(tracer.session().unwrap()).unwrap();
    assert_eq!(
        traces.answer(&steps[0]).unwrap().unwrap().content[0],
        reasoning
    );
    let content = steps[1].content.as_ref().unwrap();
    assert_eq!(traces.messages(&content.messages).unwrap(), messages);
}

#[test]
fn repeated_context_is_stored_once() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let (mut messages, mut naive) = (Vec::new(), 0);
    let mut unique = HashSet::new();
    for turn in 1..=200 {
        messages.push(Message::from(
            format!("{turn}: {}", "a long prompt ".repeat(50)).as_str(),
        ));
        begin(&tracer, turn);
        tracer.requested(&request(&messages)).unwrap();
        tracer.finish(Outcome::Answered).unwrap();
        for message in &messages {
            let text = serde_json::to_string(message).unwrap();
            naive += text.len() as u64;
            unique.insert(text);
        }
    }
    unique.insert("Be exact.".into());
    let traces = rig.traces();
    let stored = traces.content().list().unwrap();
    assert_eq!(stored.len(), unique.len());
    let size: u64 = stored.iter().map(|(_, size)| size).sum();
    assert_eq!(
        size,
        unique.iter().map(|text| text.len() as u64).sum::<u64>()
    );
    assert!(naive > 90 * size, "{naive} {size}");
    let last = traces
        .steps(tracer.session().unwrap())
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        traces.messages(&last.content.unwrap().messages).unwrap(),
        messages
    );
}

#[test]
fn a_cut_line_harms_no_other_and_shows() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let session = tracer.session().unwrap();
    let done = record(&tracer, 1, "one");
    let cut = begin(&tracer, 2);
    let traces = rig.traces();
    let file = rig.config.root.join(session.to_string());
    let file = crate::files(&file).pop().unwrap();
    // The process dies while it writes the end of the step.
    fs::File::options()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(b"{\"line\":\"step\",")
        .unwrap();
    assert_eq!(traces.steps(session).unwrap().len(), 1);
    assert_eq!(traces.unfinished(session).unwrap(), [cut]);
    // Another process goes on.
    let next = rig.tracer();
    next.resume(session, "main", Some(done));
    let third = record(&next, 1, "three");
    let steps: Vec<_> = traces
        .steps(session)
        .unwrap()
        .iter()
        .map(|step| step.step_id)
        .collect();
    assert_eq!(steps, [done, third]);
    traces.refresh_index(&rig.index()).unwrap();
    assert_eq!(
        traces
            .find(&rig.index(), &StepFilter::default())
            .unwrap()
            .count(),
        2
    );
}

#[test]
fn a_newer_format_is_refused_and_not_passed_over() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let session = tracer.session().unwrap();
    record(&tracer, 1, "x");
    let file = crate::files(&rig.config.root.join(session.to_string()))
        .pop()
        .unwrap();
    let old = fs::read_to_string(&file).unwrap();
    // One that this version could parse, and one that it could not.
    for new in [
        old.replace("rizy.trace/1", "rizy.trace/2"),
        old.clone() + "{\"line\":\"step\",\"schema\":\"rizy.trace/2\"}\n",
    ] {
        fs::write(&file, new).unwrap();
        let read = rig.traces().steps(session);
        assert!(
            matches!(read, Err(TraceError::NewerVersion { .. })),
            "{read:?}"
        );
    }
}

#[test]
fn a_full_disk_fails_the_step_and_harms_no_other() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let session = tracer.session().unwrap();
    let first = record(&tracer, 1, "one");
    let cut = begin(&tracer, 2);
    // Nothing can be stored: the folder is a file now.
    let content = rig.config.root.join("content");
    let aside = rig.dir.path().join("aside");
    fs::rename(&content, &aside).unwrap();
    fs::write(&content, "").unwrap();
    let refused = tracer.requested(&request(&[Message::from("two")]));
    assert!(refused.is_err());
    assert!(!tracer.is_recording());
    fs::remove_file(&content).unwrap();
    fs::rename(&aside, &content).unwrap();
    let third = record(&tracer, 3, "two");
    let traces = rig.traces();
    let steps = traces.steps(session).unwrap();
    let ids: Vec<_> = steps.iter().map(|step| step.step_id).collect();
    assert_eq!(ids, [first, third]);
    assert_eq!(traces.unfinished(session).unwrap(), [cut]);
    let messages = &steps[1].content.as_ref().unwrap().messages;
    assert_eq!(traces.messages(messages).unwrap(), [Message::from("two")]);
}

#[test]
fn a_segment_that_cannot_be_written_is_an_error() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let session = tracer.session().unwrap();
    record(&tracer, 1, "one");
    let folder = rig.config.root.join(session.to_string());
    fs::rename(&folder, rig.dir.path().join("aside")).unwrap();
    fs::write(&folder, "").unwrap();
    tracer.set_level(Level::Full);
    let step = Id::generate();
    let failed = tracer.begin(harness_trace::Begin {
        step,
        turn: 2,
        data_class: None,
        branch: None,
    });
    assert!(matches!(failed, Err(TraceError::Io { .. })), "{failed:?}");
    assert!(!tracer.is_recording());
}

#[test]
fn a_summary_and_a_turn_are_never_the_same() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    record(&tracer, 2, "x");
    let step = only(rig.traces().steps(tracer.session().unwrap()).unwrap());
    let mut summary = step.clone();
    summary.turn = 0;
    assert_eq!(harness_trace::difference(&step, &step), None);
    let difference = harness_trace::difference(&step, &summary);
    assert_eq!(difference, Some("which requests are made"));
}

#[test]
fn an_identifier_is_used_once() {
    let rig = Rig::new(Level::Metadata);
    let (traces, session, step) = (rig.traces(), Id::generate(), Id::generate());
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    writer.start(step, None).unwrap();
    assert!(writer.start(step, None).is_err());
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    assert!(writer.start(step, None).is_err());
}

#[test]
fn a_subagent_never_takes_over_the_session() {
    let rig = Rig::new(Level::Off);
    let tracer = rig.tracer();
    let session = tracer.session();
    tracer.child().resume(Id::generate(), "main", None);
    assert_eq!(tracer.session(), session);
}
