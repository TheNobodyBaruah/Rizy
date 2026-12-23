use crate::{Rig, record};
use harness_trace::{
    Graded, Id, Judgement, Level, Line, SegmentWriter, StepFilter, TraceError, compare_scores,
};
use std::fs;

fn oracle(pass: bool) -> Judgement {
    Judgement::Oracle {
        oracle: "balance".into(),
        version: "2.1".into(),
        pass,
    }
}

fn score(rubric_version: &str, score: f64, sample_size: u32) -> Judgement {
    let (rubric, rubric_version) = ("clarity".into(), rubric_version.into());
    Judgement::Rubric {
        rubric,
        rubric_version,
        score,
        sample_size,
    }
}

#[test]
fn verdicts_add_up_and_repeating_one_changes_nothing() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let (step, session) = (record(&tracer, 1, "x"), tracer.session().unwrap());
    let traces = rig.traces();
    let before = traces.steps(session).unwrap();
    let first = Graded::now(step, "checker", "1", oracle(false));
    let note = "fine, but my key is sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789".into();
    let human = Graded::now(
        step,
        "person",
        "1",
        Judgement::Human {
            pass: Some(true),
            note,
        },
    );
    assert!(traces.grade(session, &first).unwrap());
    assert!(traces.grade(session, &human).unwrap());
    // The same grader again, even with another opinion.
    assert!(
        !traces
            .grade(session, &Graded::now(step, "checker", "1", oracle(true)))
            .unwrap()
    );
    // A newer version of it is another grader.
    assert!(
        traces
            .grade(session, &Graded::now(step, "checker", "2", oracle(true)))
            .unwrap()
    );
    let verdicts = traces.verdicts(session).unwrap();
    assert_eq!(verdicts.len(), 3);
    assert_eq!(verdicts[0], first);
    assert!(!format!("{verdicts:?}").contains("abcdefghijkl"));
    assert_eq!(traces.steps(session).unwrap(), before);
    let nobody = Graded::now(Id::generate(), "checker", "1", oracle(true));
    assert!(matches!(
        traces.grade(session, &nobody),
        Err(TraceError::UnknownStep(_))
    ));
}

#[test]
fn scores_made_differently_cannot_be_compared() {
    let step = Id::generate();
    let by = |version: &str, judgement| Graded::now(step, "judge", version, judgement);
    let base = by("1", score("3", 0.75, 20));
    let difference = compare_scores(&base, &by("1", score("3", 0.5, 20))).unwrap();
    assert!((difference - 0.25).abs() < 1e-9);
    for other in [
        by("1", score("4", 0.5, 20)),
        by("1", score("3", 0.5, 5)),
        by("2", score("3", 0.5, 20)),
        by("1", oracle(true)),
    ] {
        assert!(compare_scores(&base, &other).is_err(), "{other:?}");
    }
}

#[test]
fn failed_steps_are_found_through_the_index_alone() {
    let rig = Rig::new(Level::Full);
    let tracer = rig.tracer();
    let session = tracer.session().unwrap();
    let ids: Vec<_> = (1..=4)
        .map(|turn| record(&tracer, turn, &format!("t{turn}")))
        .collect();
    let (traces, index) = (rig.traces(), rig.index());
    traces
        .grade(session, &Graded::now(ids[0], "checker", "1", oracle(true)))
        .unwrap();
    traces
        .grade(session, &Graded::now(ids[1], "checker", "1", oracle(false)))
        .unwrap();
    let person = Judgement::Human {
        pass: Some(false),
        note: String::new(),
    };
    traces
        .grade(session, &Graded::now(ids[2], "person", "1", person))
        .unwrap();
    // A verdict given during a step counts as well, also one that is not the first.
    let mut step = traces.steps(session).unwrap().pop().unwrap();
    step.step_id = Id::generate();
    step.verdicts = vec![oracle(true), oracle(false)];
    let mut writer = SegmentWriter::create(&traces, session, Level::Full, "test").unwrap();
    writer.start(step.step_id, None).unwrap();
    writer.finish(&step).unwrap();

    fs::rename(rig.config.root.join("content"), rig.dir.path().join("gone")).unwrap();
    let campaign = Some("campaign-1".into());
    let filter = StepFilter {
        campaign,
        failed_oracle: true,
        ..StepFilter::default()
    };
    let find = |filter: &StepFilter| -> Vec<Id> {
        let steps = traces.find(&index, filter).unwrap();
        steps.map(|step| step.unwrap().step_id).collect()
    };
    assert_eq!(find(&filter), [ids[1], step.step_id]);
    let elsewhere = StepFilter {
        campaign: Some("campaign-2".into()),
        ..filter.clone()
    };
    assert!(find(&elsewhere).is_empty());
    let model = |model: &str| StepFilter {
        model: Some(model.into()),
        ..StepFilter::default()
    };
    assert_eq!(find(&model("acme/large")).len(), 5);
    assert!(find(&model("acme/small")).is_empty());

    // The index holds nothing of its own.
    drop(index);
    for file in fs::read_dir(rig.dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
    {
        if file.is_file() {
            fs::remove_file(file).unwrap();
        }
    }
    let steps = traces.find(&rig.index(), &filter).unwrap();
    let again: Vec<_> = steps.map(|step| step.unwrap().step_id).collect();
    assert_eq!(again, [ids[1], step.step_id]);
}

#[test]
fn a_cut_verdict_harms_no_other() {
    let rig = Rig::new(Level::Metadata);
    let tracer = rig.tracer();
    let (step, session) = (record(&tracer, 1, "x"), tracer.session().unwrap());
    let traces = rig.traces();
    traces
        .grade(session, &Graded::now(step, "a", "1", oracle(true)))
        .unwrap();
    let file = rig
        .config
        .root
        .join(session.to_string())
        .join("verdicts.jsonl");
    let whole = fs::read_to_string(&file).unwrap();
    fs::write(&file, whole.clone() + &whole[..40]).unwrap();
    traces
        .grade(session, &Graded::now(step, "b", "1", oracle(true)))
        .unwrap();
    let mut verdicts = 0;
    traces
        .lines(session, |line| {
            verdicts += usize::from(matches!(line, Line::Graded(_)))
        })
        .unwrap();
    assert_eq!(verdicts, 2);
}
