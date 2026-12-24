//! Jobs in the real process sandbox (FR-7.1, FR-7.2).
//!
//! These tests need bubblewrap. Where it does not work they fail; they are never skipped.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{Ending, JobSpec, JobState, Jobs, Local};
use harness_sandbox::ProcessSandbox;
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time::sleep;

fn local(site: &Site) -> Local {
    let mut sandbox = ProcessSandbox::new(&site.dir.path().join("home"));
    sandbox.cgroups = Some(std::env::var_os("RIZY_TEST_CGROUPS").is_some());
    site.local(Arc::new(sandbox))
}

/// A walk with made-up numbers: a step depends on the one before and on the seed.
const WALK: &str = r#"
BEGIN {
    x = seed
    for (step = 1; step <= 200; step++) {
        x = (x * 1103515245 + 12345) % 2147483648
        printf "%d %.6f\n", step, x / 2147483648
    }
}"#;

fn walk(seed: &str) -> JobSpec {
    let mut spec = with_result(script(r#"awk -v seed="$SEED" "$WALK" > out/result"#));
    spec.env.insert("SEED".into(), seed.into());
    spec.env.insert("WALK".into(), WALK.into());
    spec
}

#[tokio::test]
async fn the_same_job_twice_gives_identical_bytes() {
    let site = Site::new();
    let jobs = site.jobs(local(&site));
    let (one, two) = (run(&jobs, walk("7")).await, run(&jobs, walk("7")).await);
    assert_eq!(one.ending, Ending::Succeeded, "{one:?}");
    assert_eq!(result(&site, &one).lines().count(), 200);
    assert_eq!(one.outputs, two.outputs);
    assert_ne!(one.outputs, run(&jobs, walk("8")).await.outputs);
}

trait Lines {
    fn lines(&self) -> std::str::Lines<'_>;
}

impl Lines for Vec<u8> {
    fn lines(&self) -> std::str::Lines<'_> {
        str::from_utf8(self).unwrap().lines()
    }
}

#[tokio::test]
async fn a_program_sees_its_inputs_and_cannot_change_them() {
    let site = Site::new();
    let jobs = site.jobs(local(&site));
    let work = "cat in/data > out/result; echo x > in/data && exit 9; echo x > new && exit 9; true";
    let mut spec = with_result(script(work));
    let input = site.content.put(b"given").unwrap();
    spec.inputs.insert("data".into(), input);
    let end = run(&jobs, spec).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    assert_eq!(result(&site, &end), b"given");
    assert_eq!(site.content.get(input).unwrap(), b"given");
}

#[tokio::test]
async fn logs_stream_back_while_the_job_runs() {
    let site = Site::new();
    let jobs = site.jobs(local(&site));
    let id = jobs
        .submit(script("echo first; sleep 4; echo last"))
        .await
        .unwrap();
    let working = tokio::spawn(Arc::clone(&jobs).work());
    let start = Instant::now();
    while jobs.log(id, 0).unwrap() != b"first\n" {
        assert!(start.elapsed() < Duration::from_secs(20), "nothing came");
        sleep(Duration::from_millis(20)).await;
    }
    let state = jobs.status(id).unwrap().state;
    assert!(matches!(state, JobState::Running { .. }), "{state:?}");
    working.abort();
}

#[tokio::test]
async fn a_program_over_its_time_limit_is_really_gone() {
    let site = Site::new();
    let jobs = site.jobs(local(&site));
    let mut spec = script("(while true; do echo tick; sleep 0.1; done) & wait");
    spec.needs.time = Duration::from_secs(1);
    let id = jobs.submit(spec).await.unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!(end.ending, Ending::TimedOut);
    let log = jobs.log(id, 0).unwrap();
    assert!(log.starts_with(b"tick\n"));
    sleep(Duration::from_millis(500)).await;
    assert_eq!(jobs.log(id, 0).unwrap(), log);
}

const SITE: &str = "RIZY_TEST_SITE";

/// Not a test of its own: the test below starts it as another Rizy, and kills it.
#[test]
#[ignore = "started by another test"]
fn works_until_killed() {
    let Some(folder) = std::env::var_os(SITE) else {
        return;
    };
    let site = Site::at(Path::new(&folder), Duration::from_secs(1));
    let jobs: Arc<Jobs> = site.jobs(local(&site));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(jobs.work()).unwrap();
}

#[tokio::test]
async fn after_a_kill_a_job_is_neither_orphaned_nor_duplicated() {
    let folder = tempfile::tempdir().unwrap();
    let site = Site::at(folder.path(), Duration::from_secs(1));
    let jobs = site.jobs(local(&site));
    // The first time it takes too long. A program cannot know that it runs again, but it can see
    // the clock.
    let work = "for i in $(seq 30); do echo tick; sleep 0.1; done; echo done > out/result";
    let id = jobs.submit(with_result(script(work))).await.unwrap();
    let mut other = another_rizy(folder.path());
    let start = Instant::now();
    while jobs.log(id, 0).unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20), "it never began");
        sleep(Duration::from_millis(20)).await;
    }
    other.kill().unwrap();
    other.wait().unwrap();
    // The program of the first launch writes here directly.
    let written = site.work_folder().join(id.to_string()).join("1.log");
    sleep(Duration::from_millis(300)).await;
    let length = fs::metadata(&written).unwrap().len();
    let is_alive = running(&id.to_string());
    assert!(!is_alive, "the program outlived Rizy");
    sleep(Duration::from_millis(400)).await;
    assert_eq!(fs::metadata(&written).unwrap().len(), length);

    let end = finish(&jobs, id).await;
    assert_eq!(
        (&end.ending, end.launches),
        (&Ending::Succeeded, 2),
        "{end:?}"
    );
    assert_eq!(result(&site, &end), b"done\n");
}

/// FR-7.3: the run is killed after chunk four, and another process goes on.
#[tokio::test]
async fn a_kill_after_chunk_four_changes_nothing_in_the_result() {
    let folder = tempfile::tempdir().unwrap();
    let site = Site::at(folder.path(), Duration::from_secs(1));
    let jobs = site.jobs(local(&site));
    let whole = run(&jobs, spring(&site, Some(10), "0")).await;
    let id = jobs.submit(spring(&site, Some(10), "0.3")).await.unwrap();
    let mut other = another_rizy(folder.path());
    wait_for_chunk(&jobs, id, 4).await;
    other.kill().unwrap();
    other.wait().unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.finished_chunks), (&Ending::Succeeded, 10));
    assert_eq!(end.outputs, whole.outputs);
    let starts = starts(&jobs, id);
    for chunk in 1..=4 {
        assert_eq!(starts[&chunk], 1, "chunk {chunk} of {starts:?}");
    }
}

fn another_rizy(folder: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["works_until_killed", "--exact", "--ignored"])
        .env(SITE, folder)
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

/// Whether some process still works in a folder with this name.
fn running(name: &str) -> bool {
    let processes = fs::read_dir("/proc").unwrap().flatten();
    let mut folders = processes.filter_map(|one| fs::read_link(one.path().join("cwd")).ok());
    folders.any(|folder| folder.to_string_lossy().contains(name))
}
