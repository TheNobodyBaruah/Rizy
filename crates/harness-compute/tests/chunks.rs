//! Long work in short chunks (FR-7.3). What all backends share is in `parity.rs`.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{Ending, JobSpec, JobState};
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::sleep;

fn cloud(site: &Site, reclaims: fn(u32) -> bool) -> Arc<Cloud> {
    let mut cloud = Cloud::new(site.content.clone());
    cloud.reclaims = reclaims;
    Arc::new(cloud)
}

#[tokio::test]
async fn a_computer_that_is_taken_back_costs_only_its_chunk() {
    let site = Site::new();
    let jobs = site.jobs_with(cloud(&site, |_| false));
    let whole = run(&jobs, spring(&site, Some(5), "0")).await;
    let jobs = site.jobs_with(cloud(&site, |launch| launch == 3 || launch == 4));
    let id = jobs.submit(spring(&site, Some(5), "0.1")).await.unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    assert_eq!((end.finished_chunks, end.launches), (5, 7));
    assert_eq!(moved(&site, &end), moved(&site, &whole));
    let expected = BTreeMap::from([(1, 1), (2, 1), (3, 3), (4, 1), (5, 1)]);
    assert_eq!(starts(&jobs, id), expected);
}

#[tokio::test]
async fn only_the_inputs_and_the_latest_checkpoint_are_transferred() {
    let site = Site::new();
    let cloud = cloud(&site, |launch| launch == 4);
    let jobs = site.jobs_with(cloud.clone());
    let spec = spring(&site, Some(4), "0.05");
    let start = spec.inputs["start"];
    let id = jobs.submit(spec).await.unwrap();
    let mut checkpoints = vec![None];
    for chunk in 1..4 {
        work_until_chunk(&jobs, id, chunk).await;
        checkpoints.push(jobs.status(id).unwrap().checkpoint);
    }
    // The fourth launch, of the last chunk, was taken back.
    checkpoints.push(checkpoints[3]);
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
    let fetched = cloud.fetched.lock().unwrap();
    assert_eq!(fetched.len(), 5);
    for ((launch, files), checkpoint) in fetched.iter().zip(checkpoints) {
        let mut expected = BTreeMap::from([("start".to_owned(), start)]);
        expected.extend(checkpoint.map(|hash| ("checkpoint".to_owned(), hash)));
        assert_eq!(files, &expected, "{launch:?}");
    }
}

/// Rizy ends after it has noted a chunk, but before the service has deleted the launch, which still
/// says that it succeeded.
#[tokio::test]
async fn a_finished_chunk_is_not_counted_twice() {
    let site = Site::new();
    let cloud = cloud(&site, |_| false);
    cloud.is_stuck.store(true, Ordering::SeqCst);
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(spring(&site, Some(3), "0")).await.unwrap();
    work_until_chunk(&jobs, id, 1).await;
    let jobs = site.jobs_with(cloud.clone());
    let release = async {
        sleep(Duration::from_millis(300)).await;
        cloud.is_stuck.store(false, Ordering::SeqCst);
    };
    let (end, ()) = tokio::join!(finish(&jobs, id), release);
    assert_eq!((end.finished_chunks, end.launches), (3, 3), "{end:?}");
    assert_eq!(moved(&site, &end).0.len(), 100);
    assert_eq!(starts(&jobs, id), BTreeMap::from([(1, 1), (2, 1), (3, 1)]));
}

#[tokio::test]
async fn a_job_can_expire_between_two_chunks() {
    let site = Site::new();
    let cloud = cloud(&site, |_| false);
    cloud.is_stuck.store(true, Ordering::SeqCst);
    let jobs = site.jobs_with(cloud.clone());
    let mut spec = spring(&site, Some(2), "0");
    spec.needs.time = Duration::from_secs(1);
    spec.expires_after = Duration::from_secs(2);
    let id = jobs.submit(spec).await.unwrap();
    let release = async {
        sleep(Duration::from_millis(2500)).await;
        cloud.is_stuck.store(false, Ordering::SeqCst);
    };
    let (end, ()) = tokio::join!(finish(&jobs, id), release);
    assert_eq!((&end.ending, end.finished_chunks), (&Ending::Expired, 1));
    assert!(end.outputs.contains_key("1/path"), "{end:?}");
}

/// Otherwise it would go on, and perhaps cost money, until the job expires.
#[tokio::test]
async fn a_place_that_never_lets_a_chunk_finish_is_given_up() {
    let site = Site::new();
    let jobs = site.jobs_with(cloud(&site, |launch| launch > 1));
    let end = run(&jobs, spring(&site, Some(3), "0.01")).await;
    let Ending::Failed { reason } = &end.ending else {
        panic!("{end:?}")
    };
    assert!(reason.contains("shorter chunks"), "{reason}");
    assert_eq!((end.finished_chunks, end.launches), (1, 21));
    assert!(end.outputs.contains_key("checkpoint"));
}

/// More often than a job may be lost, but never twice in the same chunk.
#[tokio::test]
async fn every_chunk_can_be_interrupted() {
    let site = Site::new();
    let jobs = site.jobs_with(cloud(&site, |launch| launch % 2 == 1));
    let end = run(&jobs, spring(&site, Some(25), "0")).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    assert_eq!((end.finished_chunks, end.launches), (25, 50));
    assert_eq!(moved(&site, &end).0.len(), 100);
}

/// Whoever often closes Rizy must not lose the job for that.
#[tokio::test]
async fn stopping_rizy_often_does_not_end_a_job() {
    let site = Site::new();
    let start = || site.jobs(site.local(Arc::new(Open)));
    let submitted = start().submit(spring(&site, Some(2), "0.3")).await;
    let id = submitted.unwrap();
    for time in 1..=25 {
        let jobs = start();
        let begun = async {
            loop {
                match jobs.status(id).unwrap().state {
                    JobState::Running { launches, .. } if launches >= time => return,
                    JobState::Ended(end) => panic!("{end:?}"),
                    _ => sleep(Duration::from_millis(5)).await,
                }
            }
        };
        tokio::select! {
            () = begun => {}
            stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
        }
    }
    let end = finish(&start(), id).await;
    assert_eq!((&end.ending, end.finished_chunks), (&Ending::Succeeded, 2));
}

#[tokio::test]
async fn a_chunk_without_a_checkpoint_fails_the_job() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Open)));
    let mut spec = script("[ $RIZY_CHUNK = 2 ] || echo state > out/checkpoint");
    spec.chunks = Some(3);
    let end = run(&jobs, spec).await;
    assert!(
        matches!(&end.ending, Ending::Failed { reason } if reason.contains("checkpoint")),
        "{end:?}"
    );
    assert_eq!((end.finished_chunks, end.launches), (1, 2));
}

#[tokio::test]
async fn chunks_that_make_no_sense_are_refused() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Open)));
    let with = |change: fn(&mut JobSpec)| {
        let mut spec = spring(&site, Some(3), "0");
        change(&mut spec);
        spec
    };
    let some = site.content.put(b"some").unwrap();
    let mut taken = with(|_| {});
    taken.inputs.insert("checkpoint".into(), some);
    for (spec, reason) in [
        (with(|spec| spec.chunks = Some(0)), "chunk"),
        (with(|spec| spec.chunks = Some(1001)), "1000"),
        (
            with(|spec| spec.outputs.push("checkpoint".into())),
            "checkpoint",
        ),
        (
            with(|spec| spec.outputs.push("checkpoint/a".into())),
            "checkpoint",
        ),
        (taken, "checkpoint"),
        // Each chunk may take 20 seconds.
        (
            with(|spec| spec.expires_after = Duration::from_secs(59)),
            "expires",
        ),
    ] {
        let error = jobs.submit(spec).await.unwrap_err().to_string();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[tokio::test]
async fn names_of_chunks_are_in_order() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Open)));
    let mut spec = with_result(script(
        "echo $RIZY_CHUNK/$RIZY_CHUNKS | tee out/result > out/checkpoint",
    ));
    spec.chunks = Some(11);
    let end = run(&jobs, spec).await;
    let names: Vec<_> = end.outputs.keys().map(String::as_str).collect();
    assert_eq!(names[0], "01/result");
    assert_eq!(names[10], "11/result");
    assert_eq!(names[11], "checkpoint");
    assert_eq!(
        site.content.get(end.outputs["02/result"]).unwrap(),
        b"2/11\n"
    );
}

/// Each launch may write 16 MB, and there can be thousands.
#[tokio::test]
async fn the_log_of_all_chunks_together_is_limited() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Open)));
    let mut spec = script("head -c 15000000 /dev/zero; echo > out/checkpoint");
    spec.chunks = Some(6);
    let end = run(&jobs, spec).await;
    assert_eq!(end.ending, Ending::Succeeded);
    assert!(end.log_lost.unwrap().contains("64 MB"));
    let log = site.content.file(end.log.unwrap()).unwrap();
    let length = std::fs::metadata(log).unwrap().len();
    assert!((60 << 20..=65 << 20).contains(&length), "{length}");
}

/// Written by the version before there were chunks.
#[tokio::test]
async fn a_job_that_an_older_version_began_can_be_finished() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Open)));
    let id = jobs.submit(script("true")).await.unwrap();
    let database = site.database();
    let job = database.claim_job("job:local", Duration::ZERO);
    let job = job.unwrap().unwrap();
    let old = json!({ "launch": 1, "log_start": 0, "log_lost": null, "end": null });
    database.checkpoint_job(&job.lease, &old).unwrap();
    let state = jobs.status(id).unwrap().state;
    assert!(matches!(state, JobState::Running { launches: 1, .. }));
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 2));
}

#[test]
fn a_stored_job_with_chunks_can_be_read_by_later_versions() {
    let stored = include_str!("fixtures/job-v1-chunks.json");
    let spec: JobSpec = serde_json::from_str(stored).unwrap();
    assert_eq!(spec.chunks, Some(10));
    let same: serde_json::Value = serde_json::from_str(stored).unwrap();
    assert_eq!(serde_json::to_value(&spec).unwrap(), same);
}
