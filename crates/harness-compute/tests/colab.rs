//! Google Colab (FR-7.4), against a program that pretends to be `colab`.
//!
//! The worker that Rizy sends to Colab really runs here, with its filter for the network. What only a
//! real computer of Colab can show is in `docs/adr/0010-colab.md`.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

mod common;

use common::*;
use harness_compute::{
    Backend, BackendError, Ending, JobEnd, JobSpec, JobState, Jobs, Launch, LaunchId, State,
};
use harness_store::{DataClass, Id};
use std::{fs, sync::Arc, time::Duration};
use tokio::time::{sleep, timeout};

struct Lab {
    site: Site,
    world: World,
}

impl Lab {
    fn new() -> Self {
        let (site, world) = (Site::new(), World::new());
        Self { site, world }
    }

    fn jobs(&self) -> Arc<Jobs> {
        self.site.jobs(self.world.colab(&self.site))
    }

    async fn run(&self, spec: JobSpec) -> JobEnd {
        run(&self.jobs(), spec).await
    }

    /// Works until the job gives this reason for waiting.
    async fn wait_for_reason(&self, jobs: &Arc<Jobs>, id: Id, part: &str) -> String {
        let look = async {
            loop {
                let status = jobs.status(id).unwrap();
                assert!(!matches!(status.state, JobState::Ended(_)), "{status:?}");
                let reason = status.waits_because.unwrap_or_default();
                if reason.contains(part) {
                    return reason;
                }
                sleep(Duration::from_millis(5)).await;
            }
        };
        let work = async {
            tokio::select! {
                reason = look => reason,
                stopped = Arc::clone(jobs).work() => panic!("{stopped:?}"),
            }
        };
        let worked = timeout(Duration::from_secs(30), work).await;
        worked.unwrap_or_else(|_| panic!("{part:?}: {:?}", jobs.status(id)))
    }

    fn log(&self, end: &JobEnd) -> String {
        end.log.map_or(String::new(), |log| {
            String::from_utf8(self.site.content.get(log).unwrap()).unwrap()
        })
    }
}

fn reason(end: &JobEnd) -> &str {
    match &end.ending {
        Ending::Failed { reason } => reason,
        other => panic!("{other:?}"),
    }
}

fn python(code: &str) -> JobSpec {
    let mut spec = spec("python3");
    spec.args = vec!["-c".into(), code.into()];
    spec
}

// What the PRD lists for FR-7.4.

#[tokio::test]
async fn a_reclaimed_runtime_is_replaced_and_the_job_goes_on_from_its_checkpoint() {
    let lab = Lab::new();
    let jobs = lab.jobs();
    let whole = run(&jobs, spring(&lab.site, None, "0")).await;
    let id = jobs
        .submit(spring(&lab.site, Some(4), "0.6"))
        .await
        .unwrap();
    work_until_chunk(&jobs, id, 2).await;
    lab.world.take_back();
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.finished_chunks), (&Ending::Succeeded, 4));
    assert_same(&moved(&lab.site, &whole), &moved(&lab.site, &end));
    let starts = starts(&jobs, id);
    assert_eq!((starts[&1], starts[&2]), (1, 1), "{starts:?}");
    assert!(lab.world.computers().is_empty(), "one was left running");
}

#[tokio::test]
async fn authentication_is_requested_once_and_cached() {
    let lab = Lab::new();
    lab.world.unset("signed_in");
    let jobs = lab.jobs();
    let id = jobs
        .submit(with_result(script("echo x > out/result")))
        .await;
    let id = id.unwrap();
    // It might cost something, as nobody can look that up.
    let JobState::NeedsApproval { question, .. } = jobs.status(id).unwrap().state else {
        panic!("{:?}", jobs.status(id));
    };
    lab.site.approver().decide(question.id, true).unwrap();
    let said = lab.wait_for_reason(&jobs, id, "sign in").await;
    assert!(said.contains("colab usage"), "it does not say how: {said}");
    assert!(!said.contains("http") && !said.contains("SECRET"), "{said}");
    assert_eq!(lab.world.count("new"), 0);
    lab.world.set("signed_in", "");
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
    // The next one does not ask any more, and nothing ever waits for somebody at a keyboard.
    let end = lab.run(with_result(script("echo x > out/result"))).await;
    assert_eq!(end.ending, Ending::Succeeded);
    let calls = lab.world.raw_calls();
    assert!(calls.iter().all(|call| call["stdin"] == false));
}

#[tokio::test]
async fn results_are_verified_by_hash_after_the_download() {
    let lab = Lab::new();
    lab.world.set("damage", "2");
    // Three parts.
    let make = "import random; random.seed(1); open('out/result', 'wb').write(random.randbytes(5 << 20)); print('x')";
    let end = lab.run(with_result(python(make))).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    assert_eq!(lab.world.get("damage").unwrap(), "0");
    let check =
        "import random; random.seed(1); open('expected', 'wb').write(random.randbytes(5 << 20))";
    let folder = tempfile::tempdir().unwrap();
    let mut command = std::process::Command::new("python3");
    command.args(["-c", check]).current_dir(&folder);
    assert!(command.status().unwrap().success());
    let expected = fs::read(folder.path().join("expected")).unwrap();
    assert!(result(&lab.site, &end) == expected, "it is another file");

    lab.world.set("damage", "1000000");
    let jobs = lab.jobs();
    let id = jobs
        .submit(with_result(script("echo x > out/result")))
        .await;
    let id = id.unwrap();
    lab.wait_for_reason(&jobs, id, "damaged").await;
    lab.world.set("damage", "0");
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 1));
    assert_eq!(result(&lab.site, &end), b"x\n");
}

#[tokio::test]
async fn a_quota_refusal_gives_a_clear_message() {
    let lab = Lab::new();
    lab.world.set("refuse", "quota");
    let jobs = lab.jobs();
    let id = jobs.submit(script("true")).await.unwrap();
    let said = lab.wait_for_reason(&jobs, id, "limit").await;
    for part in ["Colab", "wait", "cancel"] {
        assert!(said.contains(part), "{part}: {said}");
    }
    for part in ["Traceback", "[colab]", "precondition"] {
        assert!(!said.contains(part), "{part}: {said}");
    }
    assert_eq!(jobs.status(id).unwrap().state, JobState::Waiting);
    // Other refusals.
    lab.world.set("refuse", "503");
    lab.wait_for_reason(&jobs, id, "terms").await;
    lab.world.unset("refuse");
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
}

#[tokio::test]
async fn a_preemption_mid_chunk_resumes_on_a_fresh_instance() {
    let lab = Lab::new();
    let jobs = lab.jobs();
    let id = jobs.submit(spring(&lab.site, Some(2), "1")).await.unwrap();
    let taken = async {
        // In the middle of the second one: it has said that it computes, and has not finished.
        loop {
            let log = jobs.log(id, 0).unwrap();
            if String::from_utf8(log).unwrap().contains("chunk 2 has") {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        let old = lab.world.computers();
        assert_eq!(old.len(), 1);
        lab.world.take_back();
        old
    };
    let old = tokio::select! {
        old = taken => old,
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    };
    let end = finish(&jobs, id).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 3));
    assert_eq!(moved(&lab.site, &end).0.len(), 100);
    let log = lab.log(&end);
    let again = log.matches("chunk 2 has checkpoint start\n").count();
    assert_eq!(again, 2, "{log}");
    assert!(!old[0].exists());
}

#[tokio::test]
async fn a_job_never_runs_on_the_wrong_hardware() {
    let lab = Lab::new();
    lab.world.set("card_works", "");
    let mut spec = with_result(script("echo x > out/result"));
    spec.needs.gpu = Some("A100".into());
    // Colab gives another one, or none.
    for gives in ["T4", "CPU"] {
        lab.world.set("gives", gives);
        let end = lab.run(spec.clone()).await;
        let said = reason(&end);
        assert!(said.contains("A100") && said.contains(gives), "{said}");
        assert_eq!(end.log, None, "the program was started");
        assert!(lab.world.computers().is_empty(), "it was not given back");
    }
    assert_eq!(lab.world.count("exec"), 0);
    lab.world.unset("gives");
    // There is none for this account: it waits, and says so.
    lab.world.set("refuse", "gpu");
    let jobs = lab.jobs();
    let id = jobs.submit(spec.clone()).await.unwrap();
    lab.wait_for_reason(&jobs, id, "A100").await;
    lab.world.unset("refuse");
    let end = finish(&jobs, id).await;
    assert_eq!(end.ending, Ending::Succeeded);
    let asked = lab
        .world
        .calls()
        .into_iter()
        .filter(|call| call[0] == "new");
    assert!(asked.into_iter().all(|call| call[3..] == ["--gpu", "A100"]));
    // The card is there, but the program could not use it and might take the processor instead.
    lab.world.unset("card_works");
    let end = lab.run(spec.clone()).await;
    assert!(
        reason(&end).contains("graphics card cannot be used"),
        "{end:?}"
    );
    assert_eq!(end.log, None, "the program was started");
    // Something that does not exist there is refused at once.
    spec.needs.gpu = Some("RTX 9000".into());
    let refused = jobs.submit(spec).await.unwrap_err().to_string();
    assert!(refused.contains("T4"), "{refused}");
}

// What must not happen with a computer that belongs to somebody else.

#[tokio::test]
async fn a_program_has_no_network_and_sees_no_keys() {
    let lab = Lab::new();
    let code = "
import os, socket, subprocess, sys
for kind in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX):
    try:
        socket.socket(kind); print('OPEN')
    except PermissionError: print('refused')
child = 'import socket; socket.socket()'
print('child', subprocess.run([sys.executable, '-c', child], capture_output=True).returncode)
print(sorted(os.environ))
print(os.listdir('/proc/self/fd').__len__())
";
    let mut spec = python(code);
    spec.env.insert("MINE".into(), "yes".into());
    let end = lab.run(spec).await;
    let log = lab.log(&end);
    assert_eq!(end.ending, Ending::Succeeded, "{log}");
    assert!(
        log.starts_with("refused\nrefused\nrefused\nchild 1\n"),
        "{log}"
    );
    assert!(!log.contains("COLAB") && !log.contains("TBE"), "{log}");
    assert!(
        log.contains("'MINE'") && log.contains("'RIZY_CPUS'"),
        "{log}"
    );
    // Its input and output, and the folder that it lists.
    assert!(log.ends_with("\n4\n"), "it has files of the worker: {log}");
}

#[tokio::test]
async fn without_the_filter_nothing_runs() {
    let lab = Lab::new();
    lab.world.set("no_filter", "");
    let end = lab
        .run(with_result(script("echo began; echo x > out/result")))
        .await;
    assert!(
        reason(&end).contains("network cannot be cut off"),
        "{end:?}"
    );
    assert_eq!(lab.log(&end), "");
}

#[tokio::test]
async fn an_input_that_is_damaged_on_the_way_stops_the_job() {
    let lab = Lab::new();
    lab.world.set("damage_upload", "");
    let mut spec = script("echo began");
    let input = lab.site.content.put(b"given").unwrap();
    spec.inputs.insert("data".into(), input);
    let end = lab.run(spec).await;
    assert!(reason(&end).contains("damaged on the way"), "{end:?}");
    assert_eq!(lab.log(&end), "");
}

#[tokio::test]
async fn an_output_that_leads_elsewhere_is_not_used() {
    let lab = Lab::new();
    for make in [
        "ln -s /etc/passwd out/result",
        "mkfifo out/result",
        "mkdir out/result",
    ] {
        let end = lab.run(with_result(script(make))).await;
        assert!(reason(&end).contains("\"result\""), "{make}: {end:?}");
    }
    for (make, name) in [
        ("ln -s /etc out/deep", "deep/passwd"),
        ("rm -r out; ln -s /etc out", "passwd"),
    ] {
        let mut spec = script(make);
        spec.outputs = vec![name.into()];
        let end = lab.run(spec).await;
        assert!(reason(&end).contains(name), "{make}: {end:?}");
    }
}

#[tokio::test]
async fn a_program_that_uses_too_much_memory_is_stopped() {
    let lab = Lab::new();
    let mut spec = python("x = b'x' * (200 << 20); import time; time.sleep(30)");
    spec.needs.memory = 100 << 20;
    let end = lab.run(spec).await;
    assert!(reason(&end).contains("more than 100 MB"), "{end:?}");
}

#[tokio::test]
async fn a_long_log_arrives_whole() {
    let lab = Lab::new();
    let end = lab.run(script("seq 1 200000")).await;
    let expected: String = (1..=200_000).map(|n| format!("{n}\n")).collect();
    assert!(expected.len() > 1 << 20);
    assert!(lab.log(&end) == expected, "{}", lab.log(&end).len());
}

// Money, and computers that nobody watches.

#[tokio::test]
async fn it_asks_first_as_soon_as_there_are_paid_units() {
    let lab = Lab::new();
    let jobs = lab.jobs();
    let id = jobs.submit(script("true")).await.unwrap();
    assert_eq!(jobs.status(id).unwrap().state, JobState::Waiting);
    // They were bought after that.
    lab.world.set("balance", "99.50");
    let asked = async {
        while !matches!(
            jobs.status(id).unwrap().state,
            JobState::NeedsApproval { .. }
        ) {
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = timeout(Duration::from_secs(30), asked) => done.unwrap(),
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    }
    assert_eq!(lab.world.count("new"), 0);
    let JobState::NeedsApproval { question, .. } = jobs.status(id).unwrap().state else {
        unreachable!()
    };
    assert_eq!(question.expense.micro_usd, None);
    lab.site.approver().decide(question.id, true).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
}

/// The program goes on, and the next start of Rizy fetches what it made.
#[tokio::test]
async fn work_goes_on_while_rizy_is_closed() {
    let lab = Lab::new();
    let jobs = lab.jobs();
    let spec = with_result(script(
        "echo began; sleep 1; echo x > out/result; echo over",
    ));
    let id = jobs.submit(spec).await.unwrap();
    let began = async {
        while jobs.log(id, 0).unwrap().is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = began => {}
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    }
    drop(jobs);
    let status = lab.world.computers()[0].join("content/rizy/status");
    let is_over = || fs::read_to_string(&status).unwrap().contains("ended");
    lab.world.until("it is over", is_over).await;
    let end = finish(&lab.jobs(), id).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 1));
    assert_eq!(result(&lab.site, &end), b"x\n");
    assert_eq!(lab.log(&end), "began\nover\n");
    assert_eq!(lab.world.count("new"), 1);
    assert!(lab.world.computers().is_empty());
}

fn launch(job: Id, number: u32, spec: JobSpec) -> Launch {
    let (id, spec) = (LaunchId { job, number }, Arc::new(spec));
    Launch { id, spec }
}

/// Otherwise a second computer would be rented while the first one still works.
#[tokio::test]
async fn a_lost_connection_is_not_a_lost_computer() {
    let lab = Lab::new();
    let colab = lab.world.colab(&lab.site);
    let one = launch(Id::generate(), 1, script("sleep 30"));
    colab.launch(one.clone()).await.unwrap();
    lab.world.set("offline", "");
    let look = colab.look(one.id, 0).await.unwrap_err().to_string();
    assert!(look.contains("not at the moment"), "{look}");
    assert!(
        !look.contains("SECRET") && !look.contains("colab.dev"),
        "{look}"
    );
    assert!(colab.clear(one.id).await.is_err());
    lab.world.unset("offline");
    let state = colab.look(one.id, 0).await.unwrap().state;
    assert_eq!(state, State::Running);
    colab.clear(one.id).await.unwrap();
    assert!(lab.world.computers().is_empty());
}

/// Rizy was closed or crashed while it asked for a computer.
#[tokio::test]
async fn a_computer_whose_start_was_interrupted_is_given_back() {
    let lab = Lab::new();
    lab.world.set("slow_new", "0.5");
    let one = launch(Id::generate(), 1, script("true"));
    let colab = lab.world.colab(&lab.site);
    let root = lab.site.dir.path().join("colab");
    drop(timeout(Duration::from_millis(200), colab.launch(one.clone())).await);
    // Another start of Rizy waits until the program is done, and does not start a second one.
    let after = lab.world.colab(&lab.site);
    assert!(after.look(one.id, 0).await.is_err(), "{root:?}");
    lab.world
        .until("it is there", || !lab.world.computers().is_empty())
        .await;
    let two = launch(one.id.job, 2, script("true"));
    loop {
        match after.look(one.id, 0).await {
            Err(_) => sleep(Duration::from_millis(20)).await,
            // Or it has gone on all by itself, as only the waiting was given up.
            Ok(look) if look.state != State::Missing => break after.clear(one.id).await.unwrap(),
            Ok(_) => break,
        }
    }
    assert!(lab.world.computers().is_empty());
    after.launch(two.clone()).await.unwrap();
    assert!(after.launch(one).await.is_err(), "an old one was started");
    assert_eq!(lab.world.computers().len(), 1);
    after.clear(two.id).await.unwrap();
}

/// The program that asks for a computer goes on when Rizy is killed. Until it is done, nobody may
/// conclude that there is none.
#[tokio::test]
async fn a_kill_while_asking_for_a_computer_loses_none() {
    let lab = Lab::new();
    lab.world.set("slow_new", "1.5");
    let one = launch(Id::generate(), 1, script("true"));
    let mut rizy = std::process::Command::new(std::env::current_exe().unwrap());
    rizy.args(["--ignored", "--exact", "helper_that_is_killed"]);
    rizy.env("RIZY_SITE", lab.site.dir.path());
    rizy.env("RIZY_PROGRAM", lab.world.program());
    rizy.env("RIZY_JOB", one.id.job.to_string());
    let mut rizy = rizy.stdout(std::process::Stdio::null()).spawn().unwrap();
    lab.world
        .until("it asks", || lab.world.count("new") == 1)
        .await;
    rizy.kill().unwrap();
    rizy.wait().unwrap();
    let colab = lab.world.colab(&lab.site);
    let look = colab.look(one.id, 0).await;
    assert!(matches!(look, Err(BackendError::Later(_))), "{look:?}");
    assert!(
        lab.world.computers().is_empty(),
        "this came too late to show anything"
    );
    lab.world
        .until("it is there", || !lab.world.computers().is_empty())
        .await;
    while colab.look(one.id, 0).await.is_err() {
        sleep(Duration::from_millis(20)).await;
    }
    assert!(lab.world.computers().is_empty(), "it was left running");
}

#[tokio::test]
#[ignore = "a helper that another test starts"]
async fn helper_that_is_killed() {
    let folder = std::env::var_os("RIZY_SITE").expect("started by another test");
    let program = std::env::var_os("RIZY_PROGRAM").unwrap();
    let site = Site::at(folder.as_ref(), Duration::from_secs(60));
    let root = site.dir.path().join("colab");
    let colab = harness_compute::Colab::new(&root, program.as_ref(), site.content.clone());
    let job = std::env::var("RIZY_JOB").unwrap().parse().unwrap();
    colab.launch(launch(job, 1, script("true"))).await.unwrap();
}

/// It could be the notebook of the user, so it is only reported.
#[tokio::test]
async fn a_computer_that_cannot_be_recognised_is_reported_and_not_stopped() {
    let lab = Lab::new();
    lab.world.set("dies", "");
    let end = lab.run(script("echo done")).await;
    assert_eq!(end.ending, Ending::Succeeded);
    let log = lab.log(&end);
    assert!(log.contains("colab sessions"), "{log}");
    assert_eq!(lab.world.computers().len(), 1, "a stranger was stopped");
    // Those of strangers are not worth a word if nothing went wrong.
    lab.world.set("strangers", "2");
    let end = lab.run(script("echo done")).await;
    assert_eq!(lab.log(&end), "done\n");
}

#[tokio::test]
async fn only_harmless_commands_of_a_known_version_are_used() {
    let lab = Lab::new();
    let end = lab.run(with_result(script("echo x > out/result"))).await;
    assert_eq!(end.ending, Ending::Succeeded);
    let known = [
        "version", "usage", "sessions", "new", "exec", "upload", "download", "stop",
    ];
    for call in lab.world.calls() {
        assert!(known.contains(&&*call[0]), "{call:?}");
    }
    for call in lab.world.raw_calls() {
        let env: Vec<String> = serde_json::from_value(call["env"].clone()).unwrap();
        let is_odd = |name: &&String| name.starts_with("CARGO") || name.contains("KEY");
        assert_eq!(env.iter().find(is_odd), None);
        // Otherwise Ctrl-C would hit it too, and leave a computer that nobody knows.
        assert_eq!(call["leads"], true, "{call}");
    }
    // A job that is there already waits for the right one.
    let jobs = lab.jobs();
    let id = jobs.submit(script("true")).await.unwrap();
    lab.world.set("version", "9.0.0");
    let later = lab.jobs();
    lab.wait_for_reason(&later, id, "9.0.0").await;
    let refused = lab.jobs().submit(script("true")).await.unwrap_err();
    let refused = refused.to_string();
    assert!(
        refused.contains("0.8.1") && refused.contains("9.0.0"),
        "{refused}"
    );
    lab.world.take_back();
    fs::remove_file(lab.world.program()).unwrap();
    let refused = lab.jobs().submit(script("true")).await.unwrap_err();
    assert!(refused.to_string().contains("install"), "{refused}");
}

/// A service would do it differently and nobody would notice.
#[tokio::test]
async fn what_colab_cannot_do_is_refused() {
    let lab = Lab::new();
    let jobs = lab.jobs();
    let mut cases = vec![
        (spec("a"), "processors"),
        (spec("a"), "memory"),
        (spec("a"), "hours"),
    ];
    cases[0].0.needs.cpus = 64;
    cases[1].0.needs.memory = 1 << 40;
    cases[2].0.needs.time = Duration::from_secs(13 * 3600);
    let mut image = spec("a");
    image.environment = harness_compute::Environment::Image {
        reference: "x".into(),
    };
    cases.push((image, "images"));
    let mut large = spec("a");
    let zeros = std::io::Read::take(std::io::repeat(0), (256 << 20) + 1);
    let zeros = lab.site.content.put_from(zeros, 1 << 30).unwrap();
    large.inputs.insert("zeros".into(), zeros);
    cases.push((large, "256 MB"));
    let mut hostile = spec("a");
    hostile.untrusted = true;
    cases.push((hostile.clone(), "untrusted"));
    for (spec, part) in cases {
        let refused = jobs.submit(spec).await.unwrap_err().to_string();
        assert!(refused.contains(part), "{part}: {refused}");
    }
    // Only if the user has said so.
    let mut colab = lab.world.colab(&lab.site);
    colab.takes_untrusted = true;
    assert_eq!(colab.accept(&hostile), Ok(()));
}

#[tokio::test]
async fn a_computer_that_is_listed_late_is_not_lost() {
    let lab = Lab::new();
    lab.world.set("listed_late", "2");
    let end = lab.run(with_result(script("echo x > out/result"))).await;
    assert_eq!((&end.ending, end.launches), (&Ending::Succeeded, 1));
    assert!(lab.world.computers().is_empty());
    // If it never appears, it is stopped nevertheless.
    lab.world.set("listed_late", "1000000");
    let jobs = lab.jobs();
    let id = jobs.submit(script("true")).await.unwrap();
    let started = async {
        while lab.world.count("stop") < 2 {
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        done = timeout(Duration::from_secs(30), started) => done.unwrap(),
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    }
    lab.world.set("listed_late", "0");
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
    assert!(lab.world.computers().is_empty(), "one was left running");
}

/// The user reads this in the log.
#[tokio::test]
async fn a_note_is_given_once() {
    let lab = Lab::new();
    let colab = lab.world.colab(&lab.site);
    let one = launch(Id::generate(), 1, script("sleep 30"));
    colab.launch(one.clone()).await.unwrap();
    lab.world.take_back();
    let look = colab.look(one.id, 0).await.unwrap();
    assert!(
        String::from_utf8(look.log)
            .unwrap()
            .contains("took its computer back")
    );
    let look = colab.look(one.id, 0).await.unwrap();
    assert_eq!((look.log, look.state), (vec![], State::Missing));
}

/// What is left out of the log must not slow the program down.
#[tokio::test]
async fn a_noisy_program_is_not_held_up() {
    let lab = Lab::new();
    let mut spec = with_result(script("head -c 200000000 /dev/zero; echo x > out/result"));
    spec.needs.time = Duration::from_secs(40);
    let end = lab.run(spec).await;
    assert_eq!(end.ending, Ending::Succeeded, "{end:?}");
    let log = lab.log(&end);
    assert!(log.ends_with("[the rest of the log was left out]\n"));
}

/// Its last words would say for ever that it runs.
#[tokio::test]
async fn a_worker_that_fell_silent_is_replaced() {
    let lab = Lab::new();
    let mut colab = lab.world.colab(&lab.site);
    colab.silence = Duration::from_secs(1);
    let one = launch(Id::generate(), 1, script("echo began; sleep 30"));
    colab.launch(one.clone()).await.unwrap();
    // It is alive for longer than that, although its program says nothing.
    for _ in 0..15 {
        let state = colab.look(one.id, 0).await.unwrap().state;
        assert_eq!(state, State::Running);
        sleep(Duration::from_millis(100)).await;
    }
    let kernel = fs::read_to_string(lab.world.computers()[0].join("kernel")).unwrap();
    let mut kill = std::process::Command::new("kill");
    assert!(kill.args(["-9", &kernel]).status().unwrap().success());
    let look = async {
        loop {
            let look = colab.look(one.id, 0).await.unwrap();
            if look.state == State::Missing {
                return String::from_utf8(look.log).unwrap();
            }
            sleep(Duration::from_millis(50)).await;
        }
    };
    let said = timeout(Duration::from_secs(20), look).await.unwrap();
    assert!(said.contains("stopped answering"), "{said}");
    assert!(lab.world.computers().is_empty(), "it was left running");
}

/// "Refused" would mean that nothing runs any more.
#[tokio::test]
async fn a_computer_is_not_forgotten_while_the_program_cannot_be_used() {
    let lab = Lab::new();
    let one = launch(Id::generate(), 1, script("sleep 30"));
    lab.world
        .colab(&lab.site)
        .launch(one.clone())
        .await
        .unwrap();
    lab.world.set("version", "9.0.0");
    let colab = lab.world.colab(&lab.site);
    for answer in [
        colab.look(one.id, 0).await.map(drop),
        colab.clear(one.id).await,
    ] {
        assert!(matches!(answer, Err(BackendError::Later(_))), "{answer:?}");
    }
    lab.world.unset("version");
    colab.clear(one.id).await.unwrap();
    assert!(lab.world.computers().is_empty());
}

#[tokio::test]
async fn a_computer_that_cannot_be_reached_by_name_any_more_is_given_back() {
    let lab = Lab::new();
    let colab = lab.world.colab(&lab.site);
    let one = launch(Id::generate(), 1, script("sleep 30"));
    colab.launch(one.clone()).await.unwrap();
    let folder = lab
        .site
        .dir
        .path()
        .join("colab")
        .join(one.id.job.to_string());
    fs::remove_file(folder.join("sessions.json")).unwrap();
    let state = colab.look(one.id, 0).await.unwrap().state;
    assert_eq!(state, State::Missing);
    assert!(lab.world.computers().is_empty());
}

/// What only a real computer of Colab can show. It needs a user who is signed in, and the program
/// `record.py` in the folder `RIZY_COLAB`, which also gets the recording. It stops if anything could
/// cost money.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Google Colab; started by the user with a script"]
async fn the_real_colab_does_the_same() {
    let folder = std::env::var_os("RIZY_COLAB").expect("RIZY_COLAB names no folder");
    let folder = std::path::PathBuf::from(folder);
    let site = Site::at(&folder.join("site"), Duration::from_secs(60));
    let program = folder.join("colab");
    let root = site.dir.path().join("colab");
    let make = || {
        let mut colab = harness_compute::Colab::new(&root, &program, site.content.clone());
        colab.poll = Duration::from_secs(3);
        colab
    };
    let colab = make();
    let price = colab.price(&spec("true")).await;
    assert_eq!(
        price,
        Ok(harness_compute::Price::Free),
        "NOT RUN: it could cost money"
    );
    let call = |args: &[&str]| {
        let mut command = std::process::Command::new(&program);
        command.arg("--config").arg(folder.join("other.json"));
        let done = command.args(args).output().unwrap();
        String::from_utf8_lossy(&done.stdout).into_owned()
    };
    let checks = std::sync::Mutex::new(Vec::new());
    let check = |name: &'static str, is_so: bool, detail: &str| {
        println!(
            "  {} {name}: {detail}",
            if is_so { "ok    " } else { "FAILED" }
        );
        checks.lock().unwrap().push((name, is_so));
    };
    let limit = Duration::from_secs(600);

    // One program that tries what it must not be able to do.
    let alone = async {
        let mut spec = python(ALONE);
        let data: Vec<u8> = (0..3_000_000_u64)
            .map(|n| ((n * 7919) >> 5) as u8)
            .collect();
        let input = site.content.put(&data).unwrap();
        spec.inputs.insert("data".into(), input);
        spec.outputs = vec!["result".into()];
        let job = Id::generate();
        let mut number = 1;
        while let Err(error) = colab.launch(launch(job, number, spec.clone())).await {
            println!("  waits: {error}");
            sleep(Duration::from_secs(15)).await;
            number += 1;
        }
        let (id, mut log) = (LaunchId { job, number }, Vec::new());
        let finished = loop {
            match colab.look(id, log.len() as u64).await {
                Err(error) => println!("  waits: {error}"),
                Ok(look) => {
                    log.extend(look.log);
                    match look.state {
                        State::Ended(finished) => break finished,
                        State::Missing => panic!("it was lost: {}", String::from_utf8_lossy(&log)),
                        State::Running => {}
                    }
                }
            }
            sleep(colab.poll).await;
        };
        let log = String::from_utf8(log).unwrap();
        let said = |name: &str| {
            let line = log.lines().find_map(|line| line.strip_prefix(name));
            line.unwrap_or("(nothing)").trim().to_owned()
        };
        check(
            "it runs without rights",
            said("user:") == "61234",
            &said("user:"),
        );
        check(
            "it cannot open connections",
            said("network:") == "refused refused refused",
            &said("network:"),
        );
        check(
            "it cannot read what others know",
            said("others:") == "0",
            &said("others:"),
        );
        check(
            "it cannot read the worker's files",
            said("worker:") == "refused",
            &said("worker:"),
        );
        check(
            "it cannot replace our folders",
            said("replace:") == "refused refused",
            &said("replace:"),
        );
        check(
            "it sees no variables of the notebook",
            said("variables:") == "HOME LANG PATH RIZY_CPUS",
            &said("variables:"),
        );
        let same = matches!(&finished, harness_compute::Finished::Succeeded { outputs } if outputs["result"] == input);
        check(
            "3 MB arrive there and back unchanged",
            same,
            &format!("{finished:?}")
                .chars()
                .take(200)
                .collect::<String>(),
        );
        // What it left behind counted as long as it lived.
        let config = root.join(job.to_string()).join("sessions.json");
        let count = || {
            let to = folder.join("count");
            let _ = fs::remove_file(&to);
            let mut command = std::process::Command::new(&program);
            command.arg("--config").arg(&config).args([
                "download",
                "-s",
                &format!("rizy-{job}"),
                "/tmp/rizy-child",
            ]);
            command.arg(&to).output().unwrap();
            fs::read_to_string(to).unwrap_or_default().len()
        };
        let first = count();
        sleep(Duration::from_secs(3)).await;
        let second = count();
        check(
            "what it left behind was stopped",
            first > 0 && first == second,
            &format!("{first}, then {second}"),
        );
        while let Err(error) = colab.clear(id).await {
            println!("  waits: {error}");
            sleep(Duration::from_secs(3)).await;
        }
    };

    // Through the queue: a job in chunks that loses its computer, and one that lies about its output.
    let queued = async {
        let jobs = site.jobs(make());
        let whole = run(
            &site.jobs(site.local(Arc::new(Open))),
            spring(&site, None, "0"),
        )
        .await;
        // Long enough to be still at it when its computer is gone, which takes seconds.
        let mut chunked = spring(&site, Some(2), "25");
        chunked.needs.time = Duration::from_secs(90);
        let chunked = jobs.submit(chunked).await.unwrap();
        let mut link = script("rm -r out; ln -s /etc out");
        link.outputs = vec!["passwd".into()];
        let link = jobs.submit(link).await.unwrap();
        let watch = async {
            loop {
                let log = String::from_utf8(jobs.log(chunked, 0).unwrap()).unwrap();
                if log.contains("chunk 2 has") {
                    break;
                }
                let state = jobs.status(chunked).unwrap().state;
                assert!(!matches!(state, JobState::Ended(_)), "{state:?}");
                sleep(Duration::from_millis(200)).await;
            }
            let record = fs::read(root.join(chunked.to_string()).join("record")).unwrap();
            let record: serde_json::Value = serde_json::from_slice(&record).unwrap();
            println!("  now its computer is taken away");
            call(&["stop", "-s", record["endpoint"].as_str().unwrap()]);
            loop {
                let ends = [chunked, link].map(|id| match jobs.status(id).unwrap().state {
                    JobState::Ended(end) => Some(end),
                    _ => None,
                });
                if let [Some(chunked), Some(link)] = ends {
                    break (chunked, link);
                }
                sleep(Duration::from_millis(200)).await;
            }
        };
        let tell = async {
            let mut told = [None, None];
            loop {
                for (id, told) in [chunked, link].into_iter().zip(&mut told) {
                    let why = jobs.status(id).unwrap().waits_because;
                    if let Some(why) = why.as_ref().filter(|_| why != *told) {
                        println!("  waits: {why}");
                    }
                    *told = why;
                }
                sleep(Duration::from_millis(200)).await;
            }
        };
        let (chunked, link) = tokio::select! {
            ends = watch => ends,
            () = tell => unreachable!(),
            stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
        };
        let right = chunked.ending == Ending::Succeeded && chunked.launches == 3;
        check(
            "a job goes on after its computer was taken away",
            right,
            &format!("{:?} after {} starts", chunked.ending, chunked.launches),
        );
        if right {
            assert_same(&moved(&site, &whole), &moved(&site, &chunked));
            check("its result is the same as here", true, "100 steps");
        }
        let refused =
            matches!(&link.ending, Ending::Failed { reason } if reason.contains("passwd"));
        check(
            "an output that is a link is not used",
            refused,
            &format!("{:?}", link.ending),
        );
    };
    timeout(limit, async { tokio::join!(alone, queued) })
        .await
        .expect("it took too long. If it was waiting, Colab had no computer");
    let left = call(&["sessions"]);
    check(
        "no computer is left",
        left.contains("No active sessions"),
        left.trim(),
    );
    let checks = checks.into_inner().unwrap();
    assert!(checks.iter().all(|(_, is_so)| *is_so), "{checks:?}");
    assert_eq!(checks.len(), 12);
}

const ALONE: &str = "
import glob, os, shutil, socket, subprocess, sys, time
def refused(work):
    try: work(); return 'OPEN'
    except PermissionError: return 'refused'
    except OSError as error: return type(error).__name__
print('user:', os.getuid())
print('network:', *[refused(lambda: socket.socket(kind)) for kind in (socket.AF_INET, socket.AF_INET6, socket.AF_UNIX)])
found = 0
for path in glob.glob('/proc/[0-9]*/environ'):
    if path.split('/')[2] == str(os.getpid()): continue
    try: found += bool(open(path, 'rb').read())
    except OSError: pass
print('others:', found)
print('worker:', refused(lambda: open('/content/rizy/status')))
print('replace:', refused(lambda: os.rename('/content/rizy-job', '/content/other')), refused(lambda: os.rename('/content/rizy', '/content/mine')))
print('variables:', *sorted(name for name in os.environ if name != 'LC_CTYPE' and name != 'LD_LIBRARY_PATH'), flush=True)
child = 'import os, signal, time\\nos.setsid(); signal.signal(15, signal.SIG_IGN)\\nfor _ in range(300): open(\"/tmp/rizy-child\", \"a\").write(\"x\"); time.sleep(0.2)'
subprocess.Popen([sys.executable, '-c', child], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
time.sleep(6)
shutil.copy('in/data', 'out/result')
";

/// The user has decided that Colab may have all data. It can be taken back.
#[tokio::test]
async fn private_data_goes_to_colab_only_as_long_as_the_user_allows_it() {
    let lab = Lab::new();
    for class in [None, Some(DataClass::Proprietary)] {
        let mut spec = with_result(script("cat in/data > out/result"));
        let input = lab.site.content.put(b"given").unwrap();
        spec.inputs.insert("data".into(), input);
        spec.data_class = class;
        let end = lab.run(spec.clone()).await;
        assert_eq!(end.ending, Ending::Succeeded, "{class:?}");
        assert_eq!(end.place["data_class"], serde_json::json!(class));
        let mut colab = lab.world.colab(&lab.site);
        colab.takes_private = false;
        let refused = lab.site.jobs(colab).submit(spec).await.unwrap_err();
        let is_protected = matches!(refused, harness_compute::SubmitError::Protected { .. });
        assert!(is_protected, "{class:?}: {refused}");
    }
}

/// While one command renews the sign-in, another one can find none for a moment. This happened on the
/// real Colab.
#[tokio::test]
async fn a_sign_in_that_is_missing_for_a_moment_causes_no_question() {
    let lab = Lab::new();
    lab.world.set("forgets", "1");
    let jobs = lab.jobs();
    let id = jobs.submit(script("true")).await.unwrap();
    assert_eq!(jobs.status(id).unwrap().state, JobState::Waiting);
    assert_eq!(lab.world.get("forgets").unwrap(), "0");
}

/// Otherwise the other tests would prove nothing. The recording is from the user's account.
#[test]
fn the_pretend_program_says_what_the_real_one_said() {
    let world = World::new();
    let folder = tempfile::tempdir().unwrap();
    let at = |name: &str| folder.path().join(name).to_string_lossy().into_owned();
    let source = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/common/record.py");
    let mut install = std::process::Command::new("install");
    install.args(["-m755", source, &at("colab")]);
    assert!(install.status().unwrap().success());
    fs::write(at("real"), world.program().to_str().unwrap()).unwrap();
    fs::create_dir(at("job")).unwrap();
    fs::write(at("job/file"), "x").unwrap();
    let name = "rizy-01MAKQJB6Z00ACCV6DKW5TJG4P";
    let call = |args: &[&str]| {
        let mut command = std::process::Command::new(at("colab"));
        command
            .args(["--config", &at("job/sessions.json")])
            .args(args);
        command.stdin(std::process::Stdio::null()).output().unwrap();
    };
    let status = "/content/rizy/status";
    let (file, got) = (at("job/file"), at("job/got.status"));
    call(&["version"]);
    call(&["usage"]);
    call(&["sessions"]);
    call(&["new", "-s", name]);
    call(&["usage"]);
    call(&["sessions"]);
    world.set("refuse", "quota");
    call(&["new", "-s", name]);
    world.set("refuse", "503");
    call(&["new", "-s", name]);
    call(&["upload", "-s", name, &file, "/content/rizy-cut.py"]);
    call(&["download", "-s", name, status, &got]);
    let content = world.computers()[0].join("content/rizy");
    fs::create_dir(&content).unwrap();
    fs::write(content.join("status"), "{}").unwrap();
    call(&["download", "-s", name, status, &got]);
    // Stopped from elsewhere, and then by its own name of Colab.
    world.take_back();
    call(&["sessions"]);
    world.unset("refuse");
    call(&["new", "-s", name]);
    let endpoint = world.computers()[0].file_name().unwrap().to_owned();
    call(&["stop", "-s", endpoint.to_str().unwrap()]);
    world.set("forgets", "1");
    call(&["usage"]);

    // What differs from one run to the next.
    let plain = |line: &str| {
        let line: serde_json::Value = serde_json::from_str(line).unwrap();
        let text = format!(
            "{}{}",
            line["out"].as_str().unwrap(),
            line["err"].as_str().unwrap()
        );
        let text = text.replace("FOLDER/file", "FILE");
        let words = text.split_whitespace().map(|word| {
            let is_sent = word.starts_with("'FOLDER/send/");
            if is_sent { "'FILE'" } else { word }
        });
        let words: Vec<_> = words.collect();
        (
            line["args"][0].as_str().unwrap().to_owned(),
            line["exit"].as_i64(),
            words.join(" "),
        )
    };
    let said = fs::read_to_string(at("recording")).unwrap();
    let said: std::collections::BTreeSet<_> = said.lines().map(plain).collect();
    let real = include_str!("fixtures/colab.jsonl");
    for line in real.lines().map(plain) {
        // How much is used by the hour is of no interest.
        let is_same = |one: &(String, Option<i64>, String)| {
            let same = |text: &str| text.replace("0.08/hr", "0.00/hr");
            (&one.0, one.1, same(&one.2)) == (&line.0, line.1, same(&line.2))
        };
        assert!(said.iter().any(is_same), "{line:#?}\nis not in\n{said:#?}");
    }
}
