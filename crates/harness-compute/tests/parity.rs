//! What every backend must do in the same way (FR-7.6).
//!
//! To add a backend, add it to [`Where`] and to the list at the end. `local` needs bubblewrap. Where
//! that does not work its tests fail; they are never skipped.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{
    Backend, BackendError, Ending, JobEnd, JobState, Jobs, Launch, LaunchId, State,
};
use harness_sandbox::{ProcessSandbox, Sandbox};
use harness_store::Id;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;

#[derive(Clone, Copy)]
enum Where {
    /// This computer.
    Local,
    /// The same with programs that are not protected, for places where bubblewrap does not work.
    Open,
    /// The service that pretends to be far away.
    Cloud,
    /// Colab, with a program that pretends to be `colab`.
    Colab,
}

struct Stage {
    site: Site,
    place: Where,
    cloud: Arc<Cloud>,
    world: World,
}

impl Stage {
    fn new(place: Where) -> Self {
        let site = Site::new();
        let cloud = Arc::new(Cloud::new(site.content.clone()));
        let world = World::new();
        Self {
            site,
            place,
            cloud,
            world,
        }
    }

    fn backend(&self) -> Arc<dyn Backend> {
        let sandbox: Arc<dyn Sandbox> = match self.place {
            Where::Cloud => return self.cloud.clone(),
            Where::Colab => return Arc::new(self.world.colab(&self.site)),
            Where::Open => Arc::new(Open),
            Where::Local => {
                let mut sandbox = ProcessSandbox::new(&self.site.dir.path().join("home"));
                sandbox.cgroups = Some(std::env::var_os("RIZY_TEST_CGROUPS").is_some());
                Arc::new(sandbox)
            }
        };
        Arc::new(self.site.local(sandbox))
    }

    /// Each call is another start of Rizy. Only a service goes on in between.
    fn jobs(&self) -> Arc<Jobs> {
        self.site.jobs_with(self.backend())
    }
}

fn reason(end: &JobEnd) -> &str {
    match &end.ending {
        Ending::Failed { reason } => reason,
        other => panic!("{other:?}"),
    }
}

async fn results_and_logs_arrive(stage: Stage) {
    let jobs = stage.jobs();
    let mut spec = with_result(script("echo begin; cat in/data > out/result; echo end"));
    let input = stage.site.content.put(b"given").unwrap();
    spec.inputs.insert("data".into(), input);
    let end = run(&jobs, spec).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 1));
    assert_eq!(result(&stage.site, &end), b"given");
    let log = stage.site.content.get(end.log.unwrap()).unwrap();
    assert_eq!(log, b"begin\nend\n");
}

async fn failures_are_reported(stage: Stage) {
    let jobs = stage.jobs();
    let end = run(&jobs, with_result(script("echo x > out/result; exit 3"))).await;
    assert!(reason(&end).contains("code 3"), "{end:?}");
    assert!(end.outputs.is_empty());
    let end = run(&jobs, with_result(script("true"))).await;
    assert!(reason(&end).contains("\"result\""), "{end:?}");
}

async fn an_input_that_was_damaged_later_stops_the_job(stage: Stage) {
    let jobs = stage.jobs();
    let mut spec = script("echo begin");
    let input = stage.site.content.put(b"given").unwrap();
    spec.inputs.insert("data".into(), input);
    let intact = run(&jobs, spec.clone()).await;
    assert_eq!(intact.ending, Ending::Succeeded, "{intact:?}");
    let id = jobs.submit(spec).await.unwrap();
    let file = stage.site.content.file(input).unwrap();
    let mut rights = std::fs::metadata(&file).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut rights, 0o600);
    std::fs::set_permissions(&file, rights).unwrap();
    std::fs::write(&file, "other").unwrap();
    let end = finish(&jobs, id).await;
    assert!(reason(&end).contains("changed or damaged"), "{end:?}");
    assert_eq!(end.log, None, "the program was started");
}

async fn the_time_limit_stops_a_job(stage: Stage) {
    let mut spec = script("echo begin; sleep 30");
    spec.needs.time = Duration::from_millis(500);
    let end = run(&stage.jobs(), spec).await;
    assert_eq!((end.ending, end.launches), (Ending::TimedOut, 1));
}

async fn a_job_can_be_cancelled(stage: Stage) {
    let jobs = stage.jobs();
    let id = jobs.submit(spring(&stage.site, Some(100), "0.1")).await;
    let id = id.unwrap();
    work_until_chunk(&jobs, id, 2).await;
    jobs.cancel(id).unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!(end.ending, Ending::Cancelled);
    // What is finished stays useful.
    assert!((2..100).contains(&end.finished_chunks), "{end:?}");
    let paths = end.outputs.keys().filter(|name| name.ends_with("/path"));
    assert_eq!(paths.count(), end.finished_chunks as usize);
    assert!(end.outputs.contains_key("checkpoint"));
}

async fn progress_has_the_same_shape(stage: Stage) {
    let jobs = stage.jobs();
    let id = jobs.submit(spring(&stage.site, Some(3), "0.3")).await;
    let id = id.unwrap();
    assert_eq!(jobs.status(id).unwrap().state, JobState::Waiting);
    let mut seen = Vec::new();
    let watch = async {
        loop {
            match jobs.status(id).unwrap().state {
                JobState::Ended(end) => return end,
                state if seen.last() != Some(&state) => seen.push(state),
                _ => {}
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    let end = tokio::select! {
        end = watch => end,
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    };
    let running = |launches, finished_chunks| JobState::Running {
        launches,
        finished_chunks,
    };
    // The moment after each chunk may be seen or not.
    seen.retain(|state| ![running(1, 1), running(2, 2), running(3, 3)].contains(state));
    let expected = [
        JobState::Waiting,
        running(1, 0),
        running(2, 1),
        running(3, 2),
    ];
    let first = seen.iter().position(|state| *state != JobState::Waiting);
    assert_eq!(&seen[first.unwrap()..], &expected[1..]);
    assert_eq!((end.launches, end.finished_chunks), (3, 3));
}

async fn chunks_give_the_same_result_as_one_piece(stage: Stage) {
    let jobs = stage.jobs();
    let whole = run(&jobs, spring(&stage.site, None, "0")).await;
    assert_eq!(whole.ending, Ending::Succeeded);
    let whole = moved(&stage.site, &whole);
    assert_eq!(whole.0.len(), 100);
    for chunks in [1, 10] {
        let id = jobs.submit(spring(&stage.site, Some(chunks), "0")).await;
        let id = id.unwrap();
        let end = finish(&jobs, id).await;
        assert_eq!(end.ending, Ending::Succeeded);
        assert_eq!((end.finished_chunks, end.launches), (chunks, chunks));
        assert_same(&whole, &moved(&stage.site, &end));
        // Each chunk gets the inputs and the latest checkpoint, and nothing else.
        let log = String::from_utf8(jobs.log(id, 0).unwrap()).unwrap();
        let expected = (1..=chunks).map(|chunk| match chunk {
            1 => "chunk 1 has start\n".into(),
            chunk => format!("chunk {chunk} has checkpoint start\n"),
        });
        assert_eq!(log, expected.collect::<String>());
    }
}

async fn a_job_goes_on_from_its_checkpoint_after_a_stop(stage: Stage) {
    let jobs = stage.jobs();
    let whole = run(&jobs, spring(&stage.site, None, "0")).await;
    let id = jobs.submit(spring(&stage.site, Some(10), "0.1")).await;
    let id = id.unwrap();
    work_until_chunk(&jobs, id, 4).await;
    drop(jobs);
    let jobs = stage.jobs();
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.finished_chunks), (&Ending::Succeeded, 10));
    assert_same(&moved(&stage.site, &whole), &moved(&stage.site, &end));
    let starts = starts(&jobs, id);
    for chunk in (1..=4).chain(6..=10) {
        assert_eq!(starts[&chunk], 1, "chunk {chunk} of {starts:?}");
    }
    assert!(starts[&5] <= 2, "{starts:?}");
}

async fn a_job_over_the_limit_starts_only_after_a_yes(stage: Stage) {
    let jobs = stage.jobs();
    let mut spec = with_result(script("echo begin; echo done > out/result"));
    spec.needs.time = Duration::from_secs(3601);
    let id = jobs.submit(spec).await.unwrap();
    let work = Arc::clone(&jobs).work();
    let _ = tokio::time::timeout(Duration::from_millis(700), work).await;
    let state = jobs.status(id).unwrap().state;
    let JobState::NeedsApproval { question, .. } = state else {
        panic!("{state:?}")
    };
    assert!(jobs.log(id, 0).unwrap().is_empty());
    stage.site.approver().decide(question.id, true).unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 1));
    assert_eq!(result(&stage.site, &end), b"done\n");
}

/// Someone who was slow must not start what others have taken over (docs/adr/0009-jobs.md).
async fn an_old_launch_does_not_start_beside_a_newer_one(stage: Stage) {
    let backend = stage.backend();
    let job = Id::generate();
    let launch = |number| Launch {
        id: LaunchId { job, number },
        spec: Arc::new(script("echo begin; sleep 30")),
    };
    backend.launch(launch(2)).await.unwrap();
    let start = Instant::now();
    loop {
        let look = backend.look(launch(2).id, 0).await.unwrap();
        if look.log == b"begin\n" {
            break;
        }
        assert_eq!(look.state, State::Running);
        assert!(start.elapsed() < Duration::from_secs(20), "it never began");
        sleep(Duration::from_millis(20)).await;
    }
    assert!(backend.launch(launch(1)).await.is_err());
    let look = backend.look(launch(2).id, 0).await.unwrap();
    assert_eq!(look.state, State::Running);
    // It may still be stopping.
    while let Err(BackendError::Later(_)) = backend.clear(launch(2).id).await {
        sleep(Duration::from_millis(20)).await;
    }
    let look = backend.look(launch(2).id, 0).await.unwrap();
    assert_eq!(look.state, State::Missing);
}

macro_rules! suite {
    ($place:ident, $variant:ident, $($check:ident)*) => {
        mod $place {
            use super::*;
            $(#[tokio::test]
            async fn $check() {
                super::$check(Stage::new(Where::$variant)).await;
            })*
        }
    };
}

macro_rules! suites {
    ($($place:ident: $variant:ident),*) => {
        $(suite! { $place, $variant,
            results_and_logs_arrive
            failures_are_reported
            an_input_that_was_damaged_later_stops_the_job
            the_time_limit_stops_a_job
            a_job_can_be_cancelled
            progress_has_the_same_shape
            chunks_give_the_same_result_as_one_piece
            a_job_goes_on_from_its_checkpoint_after_a_stop
            an_old_launch_does_not_start_beside_a_newer_one
            a_job_over_the_limit_starts_only_after_a_yes
        })*
    };
}

suites! { local: Local, open: Open, cloud: Cloud, colab: Colab }
