//! What a job may ask for, and what becomes of it (FR-7.1). No real sandbox is needed here.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{Ending, Environment, JobSpec, SubmitError};
use harness_sandbox::Tier;
use harness_store::{ContentHash, DataClass};
use std::{fs, os::unix::fs::symlink, path::Path, sync::Arc, time::Duration};
use tokio::time::Instant;

/// Makes a job impossible.
type Change = Box<dyn Fn(&mut JobSpec)>;

/// Leaves something in the output folder.
type Leave = Box<dyn Fn(&Path) + Send + Sync>;

fn reason(end: &harness_compute::JobEnd) -> &str {
    match &end.ending {
        Ending::Failed { reason } => reason,
        other => panic!("{other:?}"),
    }
}

/// Submits a job that must be refused, and returns why. Nothing may have been stored.
async fn refusal(site: &Site, sandbox: Arc<Pretend>, spec: JobSpec) -> String {
    let jobs = site.jobs(site.local(sandbox.clone()));
    let error = jobs.submit(spec).await.unwrap_err();
    let left = site.database().claim_job("job:local", Duration::ZERO);
    assert!(left.unwrap().is_none(), "it was queued all the same");
    assert_eq!(sandbox.count(), 0);
    error.to_string()
}

#[tokio::test]
async fn a_job_gets_its_inputs_and_its_outputs_are_stored() {
    let site = Site::new();
    let sandbox = Arc::new(Pretend::new(|folder, _| {
        let input = fs::read(folder.join("in/data/numbers")).unwrap();
        fs::create_dir(folder.join("out/deep")).unwrap();
        fs::write(folder.join("out/deep/copy"), input).unwrap();
        0
    }));
    let jobs = site.jobs(site.local(sandbox.clone()));
    let mut spec = spec("copy");
    let input = site.content.put(b"1 2 3").unwrap();
    spec.inputs.insert("data/numbers".into(), input);
    spec.outputs = vec!["deep/copy".into()];
    let end = run(&jobs, spec).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    assert_eq!(end.outputs["deep/copy"], input);
    assert_eq!(end.launches, 1);

    let command = sandbox.commands.lock().unwrap()[0].clone();
    assert_eq!(command.memory, Some(512 << 20));
    assert_eq!(command.timeout, Some(Duration::from_secs(20)));
    let folder = command.folder.unwrap();
    assert_eq!(
        command.writes,
        [folder.join("out")],
        "inputs stay as they are"
    );
    assert!(!folder.exists(), "nothing is left in the work folder");
}

#[tokio::test]
async fn a_job_whose_input_does_not_verify_is_refused_before_it_starts() {
    let site = Site::new();
    let hash = site.content.put(b"right").unwrap();
    let path = site.content.file(hash).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, "wrong").unwrap();
    for (hash, expected) in [
        (hash, "changed or damaged"),
        (ContentHash::of(b"never stored"), "not in the content store"),
    ] {
        let mut spec = spec("work");
        spec.inputs.insert("data".into(), hash);
        let said = refusal(&site, Arc::new(Pretend::working()), spec).await;
        assert!(said.contains(expected), "{said}");
    }
}

/// It can also be damaged while the job waits.
#[tokio::test]
async fn an_input_that_was_damaged_later_stops_the_job_too() {
    let site = Site::new();
    let sandbox = Arc::new(Pretend::working());
    let jobs = site.jobs(site.local(sandbox.clone()));
    let hash = site.content.put(b"right").unwrap();
    let mut spec = spec("work");
    spec.inputs.insert("data".into(), hash);
    let id = jobs.submit(spec).await.unwrap();
    let path = site.content.file(hash).unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, "wrong").unwrap();
    let end = finish(&jobs, id).await;
    assert!(reason(&end).contains("changed or damaged"), "{end:?}");
    assert_eq!(sandbox.count(), 0, "the program ran on wrong data");
}

#[tokio::test(start_paused = true)]
async fn a_job_over_its_time_limit_is_stopped_and_reported() {
    let site = Site::new();
    let mut sandbox = Pretend::working();
    sandbox.takes = Duration::from_secs(3600);
    let sandbox = Arc::new(sandbox);
    let jobs = site.jobs(site.local(sandbox.clone()));
    let start = Instant::now();
    let end = run(&jobs, with_result(spec("work"))).await;
    assert_eq!(end.ending, Ending::TimedOut);
    assert!(end.outputs.is_empty());
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(*sandbox.ended.lock().unwrap(), 0);
}

#[tokio::test]
async fn what_this_computer_cannot_do_is_refused_and_not_done_differently() {
    let site = Site::new();
    let image = Environment::Image {
        reference: "example.org/tool@sha256:00".into(),
    };
    let lock = Environment::LockFile {
        content: ContentHash::of(b"lock"),
    };
    let changes: [(&str, Change); 9] = [
        (
            "container images",
            Box::new(move |s| s.environment = image.clone()),
        ),
        (
            "lock files",
            Box::new(move |s| s.environment = lock.clone()),
        ),
        (
            "graphics cards",
            Box::new(|s| s.needs.gpu = Some("t4".into())),
        ),
        ("processors", Box::new(|s| s.needs.cpus = 5)),
        ("memory", Box::new(|s| s.needs.memory = 5 << 30)),
        ("microvm", Box::new(|s| s.untrusted = true)),
        ("at least one processor", Box::new(|s| s.needs.cpus = 0)),
        ("time limit", Box::new(|s| s.needs.time = Duration::ZERO)),
        (
            "expires",
            Box::new(|s| s.expires_after = Duration::from_secs(1)),
        ),
    ];
    for (expected, change) in changes {
        let mut spec = spec("work");
        change(&mut spec);
        let said = refusal(&site, Arc::new(Pretend::working()), spec).await;
        assert!(said.contains(expected), "{expected}: {said}");
    }
}

/// With the network, a job could give another result each time, and could be started again after a
/// crash although its first request had arrived.
#[tokio::test]
async fn a_sandbox_with_network_is_not_used_for_jobs() {
    let mut sandbox = Pretend::working();
    sandbox.hosts = vec!["example.com".into()];
    let said = refusal(&Site::new(), Arc::new(sandbox), spec("work")).await;
    assert!(said.contains("network"), "{said}");
}

#[tokio::test]
async fn names_that_lead_out_of_the_folder_are_refused() {
    let site = Site::new();
    for name in ["../x", "/etc/x", "a/../../x", "", ".", "a//b", "a/", "x\0y"] {
        let mut wanted = spec("work");
        wanted.outputs = vec![name.into()];
        let mut given = spec("work");
        given
            .inputs
            .insert(name.into(), site.content.put(b"x").unwrap());
        for spec in [wanted, given] {
            let said = refusal(&site, Arc::new(Pretend::working()), spec).await;
            assert!(said.contains("not a plain file name"), "{name:?}: {said}");
        }
    }
}

/// Jobs are stored in the database, where a key must not be.
#[tokio::test]
async fn a_job_with_a_real_key_is_not_stored() {
    let site = Site::new();
    // Made up, but of the right form.
    let key = format!("sk-ant-api03-{}", "a1B2".repeat(20));
    let mut in_argument = spec("work");
    in_argument.args = vec![key.clone()];
    let mut in_variable = spec("work");
    in_variable.env.insert("TOKEN".into(), key.clone());
    for spec in [in_argument, in_variable] {
        let said = refusal(&site, Arc::new(Pretend::working()), spec).await;
        assert!(
            said.contains("credential") && !said.contains(&key),
            "{said}"
        );
    }
}

/// A job's program is not trusted with what it leaves behind.
#[tokio::test]
async fn outputs_cannot_smuggle_other_files_into_the_store() {
    let secret = "a secret outside the sandbox";
    let site = Site::new();
    let outside = site.dir.path().join("home/secret");
    let target = outside.clone();
    let cases: [(&str, Leave); 5] = [
        (
            "leads out",
            Box::new(move |out| symlink(&target, out.join("result")).unwrap()),
        ),
        (
            "leads out",
            Box::new(|out| {
                fs::remove_dir(out).unwrap();
                symlink("../../../../home", out).unwrap();
            }),
        ),
        (
            "not an ordinary file",
            Box::new(|out| fs::create_dir(out.join("result")).unwrap()),
        ),
        (
            "larger than",
            Box::new(|out| fs::write(out.join("result"), vec![0; 2 << 20]).unwrap()),
        ),
        ("No such file", Box::new(|_| {})),
    ];
    for (number, (expected, act)) in cases.into_iter().enumerate() {
        let sandbox = Pretend::new(move |folder, _| {
            act(&folder.join("out"));
            0
        });
        let jobs = site.jobs(site.local(Arc::new(sandbox)));
        fs::write(&outside, secret).unwrap();
        fs::write(site.dir.path().join("home/result"), secret).unwrap();
        let end = run(&jobs, with_result(spec("work"))).await;
        // Which reason is given for the second depends on the kernel's order of checks.
        if number != 1 {
            assert!(reason(&end).contains(expected), "{number}: {end:?}");
        }
        assert!(end.outputs.is_empty(), "{number}: {end:?}");
        assert!(
            !site.content.contains(ContentHash::of(secret.as_bytes())),
            "{number}"
        );
    }
    assert!(outside.exists(), "cleaning up followed a link");
}

/// A program can take away the right to delete its files.
#[tokio::test]
async fn a_folder_that_cannot_be_read_does_not_hold_a_job_up() {
    use std::os::unix::fs::PermissionsExt;
    let site = Site::new();
    let sandbox = Pretend::new(|folder, _| {
        let locked = folder.join("out/locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("file"), "x").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        0
    });
    let jobs = site.jobs(site.local(Arc::new(sandbox)));
    let id = jobs.submit(spec("work")).await.unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
    assert!(!site.work_folder().join(id.to_string()).exists());
}

#[tokio::test]
async fn a_failing_program_is_reported_with_its_code_and_log() {
    let site = Site::new();
    let sandbox = Pretend::new(|folder, watcher| {
        watcher(b"about to fail\n");
        fs::write(folder.join("out/result"), "half").unwrap();
        3
    });
    let jobs = site.jobs(site.local(Arc::new(sandbox)));
    let end = run(&jobs, with_result(spec("work"))).await;
    assert!(reason(&end).contains("code 3"), "{end:?}");
    assert!(end.outputs.is_empty(), "half a result looks like a result");
    let log = site.content.get(end.log.unwrap()).unwrap();
    assert_eq!(log, b"about to fail\n");
}

/// The rule of FR-6.1, for jobs.
#[tokio::test]
async fn with_the_sandbox_broken_no_job_runs() {
    let site = Site::new();
    let mut sandbox = Pretend::working();
    sandbox.broken = Some("no user namespaces");
    let sandbox = Arc::new(sandbox);
    let jobs = site.jobs(site.local(sandbox.clone()));
    let end = run(&jobs, with_result(spec("work"))).await;
    assert!(reason(&end).contains("no user namespaces"), "{end:?}");
    assert_eq!(sandbox.count(), 0);
}

#[tokio::test]
async fn each_job_is_in_the_audit_log_with_its_tier() {
    let site = Site::new();
    let mut sandbox = Pretend::working();
    sandbox.tier = Tier::MicroVm;
    let jobs = site.jobs(site.local(Arc::new(sandbox)));
    let mut spec = spec("work");
    spec.args = vec!["what a user pasted".into()];
    spec.untrusted = true;
    let id = jobs.submit(spec).await.unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!(end.place["sandbox_tier"], "microvm");
    let entries = site.notes.entries.lock().unwrap().clone();
    assert_eq!(site.notes.actions(), ["job_started", "job_finished"]);
    for (_, detail) in &entries {
        assert_eq!(detail["job"], id.to_string());
        assert_eq!(detail["sandbox_tier"], "microvm");
        assert!(!detail.to_string().contains("pasted"), "{detail}");
    }
    assert_eq!(entries[0].1["program"], "work");
}

#[tokio::test]
async fn a_job_that_cannot_be_audited_does_not_run() {
    let mut site = Site::new();
    site.notes = Arc::new(Notes {
        rejects: Some("job_started"),
        ..Notes::default()
    });
    let sandbox = Arc::new(Pretend::working());
    let jobs = site.jobs(site.local(sandbox.clone()));
    let end = run(&jobs, spec("work")).await;
    assert!(reason(&end).contains("audit log"), "{end:?}");
    assert_eq!(sandbox.count(), 0);
}

/// Nobody could tell later how it ended.
#[tokio::test]
async fn a_result_that_cannot_be_audited_is_not_used() {
    let mut site = Site::new();
    site.notes = Arc::new(Notes {
        rejects: Some("job_finished"),
        ..Notes::default()
    });
    let jobs = site.jobs(site.local(Arc::new(Pretend::working())));
    let end = run(&jobs, with_result(spec("work"))).await;
    assert!(reason(&end).contains("audit log"), "{end:?}");
    assert!(end.outputs.is_empty());
}

#[tokio::test]
async fn a_long_log_is_kept_and_an_endless_one_is_cut() {
    let site = Site::new();
    for (megabytes, is_cut) in [(3, false), (20, true)] {
        let sandbox = Pretend::new(move |_, watcher| {
            for _ in 0..megabytes {
                watcher(&vec![b'x'; 1 << 20]);
            }
            0
        });
        let jobs = site.jobs(site.local(Arc::new(sandbox)));
        let end = run(&jobs, spec("work")).await;
        let log = site.content.get(end.log.unwrap()).unwrap();
        let kept = log.iter().filter(|byte| **byte == b'x').count();
        assert_eq!(kept, megabytes.min(16) << 20);
        assert_eq!(
            log.ends_with(b"[the rest of the log was left out]\n"),
            is_cut
        );
    }
}

/// Neither the job nor the others.
#[tokio::test]
async fn a_log_that_cannot_be_written_costs_only_the_log() {
    let site = Site::new();
    let mut sandbox = Pretend::working();
    sandbox.says = "hello";
    let jobs = site.jobs(site.local(Arc::new(sandbox)));
    let first = jobs.submit(with_result(spec("work"))).await.unwrap();
    std::fs::remove_dir(site.dir.path().join("logs")).unwrap();
    let end = finish(&jobs, first).await;
    assert_eq!((&end.ending, end.log), (&Ending::Succeeded, None));
    assert_eq!(result(&site, &end), b"done");
    assert!(end.log_lost.is_some());
}

#[tokio::test]
async fn a_work_folder_that_cannot_be_used_is_reported() {
    let site = Site::new();
    std::fs::write(site.work_folder(), "not a folder").unwrap();
    let jobs = site.jobs(site.local(Arc::new(Pretend::working())));
    let end = run(&jobs, spec("work")).await;
    assert!(reason(&end).contains("work"), "{end:?}");
}

#[tokio::test]
async fn a_crash_beside_the_program_is_reported() {
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Pretend::new(|_, _| panic!("planned")))));
    let end = run(&jobs, spec("work")).await;
    assert!(reason(&end).contains("crashed"), "{end:?}");
}

#[tokio::test]
async fn only_the_user_can_look_into_the_folders() {
    use std::os::unix::fs::PermissionsExt;
    let site = Site::new();
    let jobs = site.jobs(site.local(Arc::new(Pretend::working())));
    run(&jobs, spec("work")).await;
    for folder in [site.work_folder(), site.dir.path().join("logs")] {
        let mode = std::fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{}", folder.display());
    }
}

#[tokio::test]
async fn protected_data_does_not_leave_this_computer() {
    let site = Site::new();
    let far = Arc::new(Far::default());
    let jobs = site.jobs_with(far.clone());
    let mut secret = spec("work");
    // If nobody knows, it could be.
    secret.data_class = None;
    let error = jobs.submit(secret.clone()).await.unwrap_err();
    assert!(matches!(error, SubmitError::Protected { .. }), "{error}");
    secret.data_class = Some(DataClass::Proprietary);
    let error = jobs.submit(secret.clone()).await.unwrap_err();
    assert!(matches!(error, SubmitError::Protected { .. }), "{error}");
    let mut open = spec("work");
    open.data_class = Some(DataClass::Internal);
    assert_eq!(run(&jobs, open).await.ending, Ending::Succeeded);
    assert_eq!(far.all_launches.lock().unwrap().len(), 1);
    let jobs = site.jobs(site.local(Arc::new(Pretend::working())));
    assert_eq!(run(&jobs, secret).await.ending, Ending::Succeeded);
}

/// The agent never says where a job runs. That is one line in the settings.
#[tokio::test]
async fn the_same_job_moves_with_the_settings() {
    let site = Site::new();
    let same = spec("work");
    let near = site.jobs(site.local(Arc::new(Pretend::working())));
    let far = site.jobs(Far::default());
    assert_eq!(run(&near, same.clone()).await.backend, "local");
    assert_eq!(run(&far, same).await.backend, "far");
}

#[test]
fn a_stored_job_from_this_version_can_be_read_by_later_ones() {
    let stored = include_str!("fixtures/job-v1.json");
    let spec: JobSpec = serde_json::from_str(stored).unwrap();
    assert_eq!(spec.program, "bash");
    assert_eq!(spec.needs.time, Duration::from_secs(90));
    let same: serde_json::Value = serde_json::from_str(stored).unwrap();
    assert_eq!(serde_json::to_value(&spec).unwrap(), same);
}
