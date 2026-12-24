//! Jobs outlive the process that submitted them (FR-7.2).
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{Backend, Ending, JobState, Jobs};
use std::{
    sync::Arc,
    time::{Duration, Instant as Clock},
};
use tokio::{runtime, time::sleep};

const MOMENT: Duration = Duration::from_millis(300);

/// Works for a while and then dies as if it had been killed: nothing is cleaned up or handed back.
fn work_and_die(jobs: &Arc<Jobs>) {
    let runtime = runtime::Builder::new_current_thread().enable_all().build();
    let runtime = runtime.unwrap();
    runtime.spawn(Arc::clone(jobs).work());
    runtime.block_on(async { sleep(MOMENT).await });
    std::mem::forget(runtime);
}

fn block_on<T>(work: impl Future<Output = T>) -> T {
    runtime::Runtime::new().unwrap().block_on(work)
}

#[test]
fn a_job_is_stored_before_it_is_launched_and_found_after_a_restart() {
    let site = Site::new();
    let id = block_on(site.jobs(Far::default()).submit(spec("work"))).unwrap();
    let after = site.jobs(Far::default());
    assert!(matches!(after.status(id).unwrap().state, JobState::Waiting));
    assert_eq!(block_on(finish(&after, id)).ending, Ending::Succeeded);
}

/// Where a service goes on working without us, the job is found there again.
#[test]
fn a_job_that_still_runs_elsewhere_is_attached_again_after_a_kill() {
    let mut site = Site::new();
    site.lease = Duration::from_millis(600);
    let far = Far {
        takes: Duration::from_millis(1500),
        ..Far::default()
    };
    let far = Arc::new(far);
    let first = site.jobs_with(far.clone());
    let id = block_on(first.submit(spec("work"))).unwrap();
    work_and_die(&first);
    assert_eq!(far.all_launches.lock().unwrap().len(), 1, "it had started");
    let end = block_on(finish(&site.jobs_with(far.clone()), id));
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
    assert_eq!(
        far.all_launches.lock().unwrap().len(),
        1,
        "it was launched twice"
    );
    assert_eq!(far.cleared.lock().unwrap().len(), 1);
}

/// Two copies of Rizy are open and both look for work.
#[test]
fn a_job_is_never_launched_twice() {
    let site = Site::new();
    let far = Arc::new(Far::default());
    let (one, two) = (site.jobs_with(far.clone()), site.jobs_with(far.clone()));
    block_on(async {
        let mut ids = Vec::new();
        for _ in 0..12 {
            ids.push(one.submit(spec("work")).await.unwrap());
        }
        let other = tokio::spawn(two.work());
        for id in ids {
            assert_eq!(finish(&one, id).await.launches, 1);
        }
        other.abort();
    });
    let launches = far.all_launches.lock().unwrap();
    let mut different = launches.clone();
    different.sort_by_key(|launch| launch.job);
    different.dedup();
    assert_eq!((launches.len(), different.len()), (12, 12));
}

/// The first copy only hangs, for longer than its claim lasts. Its program is still there, so the
/// second one has to wait until it is gone.
#[test]
fn a_job_of_a_copy_that_hangs_is_not_started_beside_it() {
    let mut site = Site::new();
    site.lease = Duration::from_millis(300);
    let mut slow = Pretend::working();
    slow.takes = Duration::from_secs(30);
    let slow = Arc::new(slow);
    let first = site.jobs(site.local(slow.clone()));
    let id = block_on(first.submit(with_result(spec("work")))).unwrap();
    let hanging = runtime::Builder::new_current_thread().enable_all().build();
    let hanging = hanging.unwrap();
    hanging.spawn(Arc::clone(&first).work());
    hanging.block_on(async {
        while slow.count() == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    });
    // From here on nobody drives the first copy.
    let quick = Arc::new(Pretend::working());
    let second = site.jobs(site.local(quick.clone()));
    let working = runtime::Runtime::new().unwrap();
    working.spawn(Arc::clone(&second).work());
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(quick.count(), 0, "it runs twice at the same time");
    // It wakes up, notices that the job is not its own any more, and stops its program.
    hanging.block_on(async { sleep(Duration::from_millis(500)).await });
    let start = Clock::now();
    while !matches!(second.status(id).unwrap().state, JobState::Ended(_)) {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "it never went on"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!((slow.count(), quick.count()), (1, 1));
    assert_eq!(*slow.ended.lock().unwrap(), 0);
    let JobState::Ended(end) = second.status(id).unwrap().state else {
        panic!()
    };
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 2));
}

/// Stopping Rizy normally hands the job back at once, without waiting for the claim to run out.
#[test]
fn a_normal_stop_hands_the_job_back() {
    let site = Site::new();
    let mut slow = Pretend::working();
    slow.takes = Duration::from_secs(30);
    let slow = Arc::new(slow);
    let first = site.jobs(site.local(slow.clone()));
    let id = block_on(async {
        let id = first.submit(spec("work")).await.unwrap();
        let _ = tokio::time::timeout(MOMENT, Arc::clone(&first).work()).await;
        id
    });
    assert_eq!(slow.count(), 1);
    let second = site.jobs(site.local(Arc::new(Pretend::working())));
    let start = Clock::now();
    assert_eq!(block_on(finish(&second, id)).ending, Ending::Succeeded);
    assert!(start.elapsed() < site.lease / 4, "{:?}", start.elapsed());
}

/// Also if it is stopped in the moment in which it has claimed a job but done nothing about it.
#[tokio::test]
async fn a_stop_right_after_the_claim_hands_the_job_back_too() {
    let site = Site::new();
    let jobs = site.jobs(Far::default());
    let id = jobs.submit(spec("work")).await.unwrap();
    tokio::select! {
        biased;
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
        () = async {} => {}
    }
    // What was stopped is dropped when the runtime gets to it.
    sleep(Duration::from_millis(50)).await;
    let job = site.database().job(id).unwrap().unwrap();
    assert_eq!((job.attempt, job.is_held), (1, false));
}

#[tokio::test]
async fn the_log_goes_on_after_a_second_start() {
    let site = Site::new();
    let mut slow = Pretend::working();
    (slow.takes, slow.says) = (Duration::from_secs(30), "the first start\n");
    let first = site.jobs(site.local(Arc::new(slow)));
    let id = first.submit(spec("work")).await.unwrap();
    let working = tokio::spawn(Arc::clone(&first).work());
    while first.log(id, 0).unwrap().is_empty() {
        sleep(Duration::from_millis(10)).await;
    }
    working.abort();
    let mut quick = Pretend::working();
    quick.says = "again\n";
    let second = site.jobs(site.local(Arc::new(quick)));
    assert_eq!(finish(&second, id).await.launches, 2);
    assert_eq!(second.log(id, 0).unwrap(), b"the first start\nagain\n");
}

/// Someone tidies up the folder with the logs.
#[tokio::test]
async fn a_log_that_was_deleted_does_not_stop_a_job() {
    let site = Site::new();
    let mut slow = Pretend::working();
    (slow.takes, slow.says) = (Duration::from_secs(30), "the first start\n");
    let first = site.jobs(site.local(Arc::new(slow)));
    let id = first.submit(spec("work")).await.unwrap();
    let working = tokio::spawn(Arc::clone(&first).work());
    while first.log(id, 0).unwrap().is_empty() {
        sleep(Duration::from_millis(10)).await;
    }
    working.abort();
    let mut again = Pretend::working();
    (again.takes, again.says) = (Duration::from_millis(600), "again\n");
    let second = site.jobs(site.local(Arc::new(again)));
    let working = tokio::spawn(Arc::clone(&second).work());
    while second.log(id, 0).unwrap().len() < 20 {
        sleep(Duration::from_millis(10)).await;
    }
    let log = site.dir.path().join("logs").join(format!("{id}.log"));
    std::fs::remove_file(log).unwrap();
    let end = loop {
        if let JobState::Ended(end) = second.status(id).unwrap().state {
            break end;
        }
        sleep(Duration::from_millis(20)).await;
    };
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 2));
    working.abort();
}

#[tokio::test]
async fn a_job_that_crashes_its_supervisor_fails_and_the_others_go_on() {
    let mut site = Site::new();
    site.lease = Duration::from_millis(200);
    let far = Arc::new(Far {
        crashes_at: Some("bad"),
        ..Far::default()
    });
    let jobs = site.jobs_with(far.clone());
    let bad = jobs.submit(spec("bad")).await.unwrap();
    let good = jobs.submit(spec("work")).await.unwrap();
    let start = std::time::Instant::now();
    let end = finish(&jobs, bad).await;
    // It is not tried again without a pause.
    assert!(start.elapsed() >= 3 * site.lease, "{:?}", start.elapsed());
    assert!(
        matches!(&end.ending, Ending::Failed { reason } if reason.contains("crashed")),
        "{end:?}"
    );
    assert_eq!(end.launches, 3);
    assert_eq!(finish(&jobs, good).await.ending, Ending::Succeeded);
}

#[tokio::test]
async fn no_more_jobs_run_at_once_than_the_settings_say() {
    let site = Site::new();
    let far = Arc::new(Far {
        takes: Duration::from_millis(200),
        ..Far::default()
    });
    let jobs = site.jobs_with(far.clone());
    let mut last = None;
    for _ in 0..5 {
        last = Some(jobs.submit(spec("work")).await.unwrap());
    }
    finish(&jobs, last.unwrap()).await;
    assert_eq!(*far.most.lock().unwrap(), 2);
}

#[tokio::test(start_paused = true)]
async fn polling_intervals_are_honoured() {
    let site = Site::new();
    let far = Far {
        every: Duration::from_secs(7),
        takes: Duration::from_secs(60),
        ..Far::default()
    };
    let far = Arc::new(far);
    let jobs = site.jobs_with(far.clone());
    run(&jobs, spec("work")).await;
    let looks = far.looks.lock().unwrap().clone();
    assert!((8..=10).contains(&looks.len()), "{}", looks.len());
    for pair in looks.windows(2) {
        let apart = pair[1] - pair[0];
        assert!(apart >= far.every && apart < far.every * 2, "{apart:?}");
    }
}

/// Also when Rizy was not running at that time.
#[test]
fn a_job_that_expired_is_stopped_and_not_started_any_more() {
    let site = Site::new();
    let mut brief = spec("work");
    brief.needs.time = Duration::from_millis(100);
    brief.expires_after = Duration::from_millis(400);

    let far = Far {
        takes: Duration::from_secs(60),
        ..Far::default()
    };
    let far = Arc::new(far);
    let end = block_on(run(&site.jobs_with(far.clone()), brief.clone()));
    assert_eq!((end.ending, end.launches), (Ending::Expired, 1));
    assert_eq!(far.cleared.lock().unwrap().len(), 1, "it still runs");

    let jobs = site.jobs_with(far.clone());
    let id = block_on(jobs.submit(brief)).unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let end = block_on(finish(&jobs, id));
    assert_eq!((end.ending, end.launches), (Ending::Expired, 0));
    assert_eq!(far.all_launches.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_cancelled_job_is_stopped() {
    let site = Site::new();
    let mut slow = Pretend::working();
    slow.takes = Duration::from_secs(30);
    let slow = Arc::new(slow);
    let jobs = site.jobs(site.local(slow.clone()));
    let id = jobs.submit(spec("work")).await.unwrap();
    let working = tokio::spawn(Arc::clone(&jobs).work());
    while slow.count() == 0 {
        sleep(Duration::from_millis(10)).await;
    }
    working.abort();
    jobs.cancel(id).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Cancelled);
    assert_eq!(*slow.ended.lock().unwrap(), 0);
    assert!(!site.work_folder().join(id.to_string()).exists());
}

#[tokio::test]
async fn a_service_that_cannot_be_reached_for_a_while_loses_no_job() {
    let site = Site::new();
    let far = Far {
        reachable_from: 3,
        ..Far::default()
    };
    let far = Arc::new(far);
    let end = run(&site.jobs_with(far.clone()), spec("work")).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
    assert_eq!(far.name(), "far");
}

/// Killed after the result was written down but before the job was closed.
#[test]
fn a_finished_job_is_not_run_again() {
    let site = Site::new();
    let far = Arc::new(Far::default());
    let jobs = site.jobs_with(far.clone());
    let id = block_on(jobs.submit(spec("work"))).unwrap();
    let database = site.database();
    let job = database
        .claim_job("job:far", Duration::ZERO)
        .unwrap()
        .unwrap();
    let end = serde_json::json!({
        "launch": 1, "log_start": 0,
        "end": { "ending": { "kind": "succeeded" }, "outputs": {}, "log": null, "launches": 1,
                 "backend": "far", "place": {} },
    });
    // The claim above has run out, but nobody else took the job.
    database.checkpoint_job(&job.lease, &end).unwrap();
    assert_eq!(block_on(finish(&jobs, id)).ending, Ending::Succeeded);
    assert_eq!(far.all_launches.lock().unwrap().len(), 0);
    assert_eq!(far.cleared.lock().unwrap().len(), 1, "it is cleaned up now");
}

#[tokio::test]
async fn the_log_can_be_followed() {
    let site = Site::new();
    let sandbox = Pretend::new(|_, watcher| {
        watcher(b"one\n");
        watcher(b"two\n");
        0
    });
    let jobs = site.jobs(site.local(Arc::new(sandbox)));
    let id = jobs.submit(spec("work")).await.unwrap();
    assert_eq!(jobs.log(id, 0).unwrap(), b"");
    finish(&jobs, id).await;
    assert_eq!(jobs.log(id, 0).unwrap(), b"one\ntwo\n");
    assert_eq!(jobs.log(id, 4).unwrap(), b"two\n");
    assert_eq!(jobs.log(id, 99).unwrap(), b"");
}

/// A service would take many attempts in a row for an attack.
#[tokio::test]
async fn the_pauses_between_failed_starts_grow() {
    let site = Site::new();
    let mut cloud = Cloud::new(site.content.clone());
    cloud.breaks = |number| number < 6;
    let cloud = Arc::new(cloud);
    let end = run(&site.jobs_with(cloud.clone()), spec("true")).await;
    assert_eq!(end.ending, Ending::Succeeded);
    let asked = cloud.asked.lock().unwrap();
    let pauses: Vec<_> = asked.windows(2).map(|two| two[1] - two[0]).collect();
    assert_eq!(pauses.len(), 5);
    // It starts with 20 ms.
    for (number, pause) in pauses.iter().enumerate() {
        let least = Duration::from_millis(20 << number);
        assert!(*pause >= least, "{number}: {pauses:?}");
    }
}
