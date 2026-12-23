//! What recording costs in memory (FR-5.1, FR-5.4).
#![allow(clippy::unwrap_used, reason = "tests")]

use harness_ai::{Completion, Content, Message, Request, StopReason};
use harness_store::ContentStore;
use harness_trace::{
    Begin, DataClass, Database, Happened, Id, Level, Outcome, SegmentWriter, StepFilter, ToolEnd,
    TraceConfig, Tracer, Traces,
};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// Counts what the whole program allocates.
struct Counting;

static COUNT: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: it passes every call on to the system's allocator unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNT.fetch_add(1, Relaxed);
        let live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
        PEAK.fetch_max(live, Relaxed);
        // SAFETY: the caller keeps the contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Relaxed);
        // SAFETY: the caller keeps the contract.
        unsafe { System.dealloc(block, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// One test, because the counters are for the whole program.
#[test]
fn recording_costs_nothing_when_off_and_exports_do_not_grow() {
    let dir = tempfile::tempdir().unwrap();
    let config = TraceConfig::off(dir.path());
    for tracer in [Tracer::off(), Tracer::new(&config, None).unwrap()] {
        nothing_when_off(&tracer);
    }
    let (few, _) = peaks(1_000);
    let (many, all) = peaks(10_000);
    // What does grow is where each step is, and the compressed columns of the result.
    let growth = many.saturating_sub(few);
    assert!(
        growth * 3 < all,
        "{growth} more bytes for 9,000 more steps; all 10,000 take {all}"
    );
}

fn nothing_when_off(tracer: &Tracer) {
    let message = Message::from("go");
    let call = Content::ToolCall {
        id: "c".into(),
        name: "echo".into(),
        arguments: 1.into(),
    };
    let answer = Completion {
        content: vec![call],
        stop_reason: StopReason::ToolUse,
        usage: None,
        abort_reason: None,
    };
    let request = Request {
        model: "acme/large".parse().unwrap(),
        system: None,
        messages: vec![message.clone()],
        tools: Vec::new(),
        max_output_tokens: 1,
    };
    let begin = Begin {
        step: Id::generate(),
        turn: 1,
        data_class: None,
        branch: None,
    };
    let before = COUNT.load(Relaxed);
    tracer.arrived(&message);
    tracer.begin(begin).unwrap();
    tracer.resolved(|| unreachable!("nothing is recorded"));
    tracer.requested(&request).unwrap();
    tracer.first_token();
    tracer.happened(|| Happened::Compaction {
        moment: "after_turn".into(),
        before: 1,
        after: 1,
    });
    tracer.answered(&answer, 1.0);
    tracer.tool_started(0, "echo");
    tracer.tool_finished(0, ToolEnd::default());
    tracer.error("no");
    let beside = tracer.beside();
    beside.begin(begin).unwrap();
    beside.finish(Outcome::Answered).unwrap();
    tracer.finish(Outcome::Answered).unwrap();
    assert_eq!(COUNT.load(Relaxed) - before, 0);
}

/// The most memory that an export takes, and that holding all the steps takes.
fn peaks(steps: u32) -> (usize, usize) {
    let dir = tempfile::tempdir().unwrap();
    let config = TraceConfig {
        level: Level::Metadata,
        ..TraceConfig::off(dir.path())
    };
    let tracer = Tracer::new(&config, None).unwrap();
    let session = tracer.session().unwrap();
    let begin = Begin {
        step: Id::generate(),
        turn: 1,
        data_class: Some(DataClass::Public),
        branch: None,
    };
    tracer.begin(begin).unwrap();
    tracer.finish(Outcome::Answered).unwrap();
    let traces = Traces::open(&config.root).unwrap();
    let mut step = traces.steps(session).unwrap().remove(0);
    let mut writer = SegmentWriter::create(&traces, session, Level::Metadata, "test").unwrap();
    for turn in 2..=steps {
        let id = Id::generate();
        writer.start(id, Some(step.step_id)).unwrap();
        step.parent_step_id = Some(step.step_id);
        (step.step_id, step.turn) = (id, turn);
        writer.finish(&step).unwrap();
    }
    drop(writer);
    let index = Database::open(&dir.path().join("rizy.db")).unwrap();
    let target = ContentStore::open(&dir.path().join("exports")).unwrap();
    let all = StepFilter::default();
    let peak = |work: &dyn Fn()| {
        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        work();
        PEAK.load(Relaxed) - start
    };
    let class = DataClass::Public;
    let export = peak(&|| {
        traces
            .export(&config, &index, &all, class, &target)
            .unwrap();
    });
    let held = peak(&|| {
        assert_eq!(traces.steps(session).unwrap().len(), steps as usize);
    });
    (export, held)
}
