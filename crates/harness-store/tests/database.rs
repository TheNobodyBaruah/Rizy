//! The operational database and the candidate ledger (FR-4.4, FR-4.7).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_store::{
    Candidate, Database, Novelty, Reference, StoreError, StructureKey, check_novelty,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(200);

fn scratch() -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep/rizy.db");
    (dir, path)
}

/// Starts one of the ignored tests below as a process of its own.
fn process(test: &str, path: &Path) -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--ignored"])
        .env("RIZY_DB", path)
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}

fn given() -> Option<Database> {
    std::env::var("RIZY_DB")
        .ok()
        .map(|path| Database::open(Path::new(&path)).unwrap())
}

#[test]
#[ignore = "started by another test"]
fn writes_until_killed() {
    let Some(db) = given() else { return };
    for number in 0..i64::MAX {
        db.audit("test", "write", &json!({ "number": number }))
            .unwrap();
    }
}

#[test]
fn a_reader_works_while_another_process_writes() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let mut writer = process("writes_until_killed", &path);
    let (mut last, mut grew, start) = (0, 0, Instant::now());
    while grew < 5 && start.elapsed() < LONG {
        let count = db.audit_log().unwrap().len();
        assert!(count >= last);
        grew += usize::from(count > last);
        last = count;
    }
    writer.kill().unwrap();
    writer.wait().unwrap();
    assert_eq!(grew, 5, "the reader never saw the writer's progress");
}

#[test]
fn a_hard_kill_corrupts_nothing() {
    let (_dir, path) = scratch();
    let mut seen = 0;
    for _ in 0..5 {
        let mut writer = process("writes_until_killed", &path);
        thread::sleep(Duration::from_millis(60));
        writer.kill().unwrap(); // SIGKILL
        writer.wait().unwrap();
        let db = Database::open(&path).unwrap();
        db.check().unwrap();
        let count = db.audit_log().unwrap().len();
        assert!(count >= seen);
        seen = count;
    }
    assert!(seen > 0, "nothing was ever written");
}

#[test]
#[ignore = "started by another test"]
fn claims_everything() {
    let Some(db) = given() else { return };
    while let Some(job) = db.claim_job("dock", LONG).unwrap() {
        db.audit("worker", "claimed", &json!(job.id.to_string()))
            .unwrap();
        db.finish_job(&job.lease, &json!("ok")).unwrap();
    }
}

#[test]
fn processes_contending_for_jobs_get_each_one_once() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let mut expected: Vec<_> = (0..40)
        .map(|n| json!(db.add_job("dock", &json!(n)).unwrap().to_string()))
        .collect();
    let workers: Vec<_> = (0..4)
        .map(|_| process("claims_everything", &path))
        .collect();
    for mut worker in workers {
        assert!(worker.wait().unwrap().success());
    }
    let mut claimed: Vec<_> = db
        .audit_log()
        .unwrap()
        .into_iter()
        .map(|e| e.detail)
        .collect();
    claimed.sort_by_key(ToString::to_string);
    expected.sort_by_key(ToString::to_string);
    assert_eq!(claimed, expected);
}

#[test]
#[ignore = "started by another test"]
fn dies_with_a_job() {
    let Some(db) = given() else { return };
    let job = db.claim_job("simulate", SHORT).unwrap().unwrap();
    db.checkpoint_job(&job.lease, &json!({ "step": 500 }))
        .unwrap();
    std::process::abort();
}

#[test]
fn a_job_whose_process_died_is_found_and_resumed() {
    let (_dir, path) = scratch();
    let id = {
        let db = Database::open(&path).unwrap();
        db.add_job("simulate", &json!({ "steps": 1000 })).unwrap()
    };
    assert!(!process("dies_with_a_job", &path).wait().unwrap().success());
    let db = Database::open(&path).unwrap();
    thread::sleep(SHORT);
    let job = db
        .claim_job("simulate", LONG)
        .unwrap()
        .expect("the job was lost");
    assert_eq!((job.id, job.attempt), (id, 2));
    assert_eq!(job.input, json!({ "steps": 1000 }));
    assert_eq!(job.checkpoint, Some(json!({ "step": 500 })));
    db.finish_job(&job.lease, &json!("done")).unwrap();
    assert!(db.claim_job("simulate", LONG).unwrap().is_none());
    assert_eq!(db.job_result(id).unwrap(), Some(json!("done")));
}

#[test]
fn a_holder_that_was_too_slow_can_change_nothing() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let id = db.add_job("dock", &json!(1)).unwrap();
    let slow = db.claim_job("dock", SHORT).unwrap().unwrap();
    assert!(db.claim_job("dock", LONG).unwrap().is_none(), "it is held");
    thread::sleep(SHORT);
    let next = db.claim_job("dock", LONG).unwrap().unwrap();
    for late in [
        db.checkpoint_job(&slow.lease, &json!(1)),
        db.renew_job(&slow.lease, LONG),
        db.finish_job(&slow.lease, &json!("late")),
    ] {
        assert!(matches!(late, Err(StoreError::LeaseLost)));
    }
    db.finish_job(&next.lease, &json!("in time")).unwrap();
    assert_eq!(db.job_result(id).unwrap(), Some(json!("in time")));
}

#[test]
fn a_renewed_lease_lasts() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    db.add_job("dock", &json!(1)).unwrap();
    let job = db.claim_job("dock", SHORT).unwrap().unwrap();
    db.renew_job(&job.lease, LONG).unwrap();
    thread::sleep(SHORT);
    assert!(db.claim_job("dock", LONG).unwrap().is_none());
}

#[test]
fn the_audit_log_can_only_grow() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    db.audit(
        "user",
        "lowered the data class",
        &json!({ "to": "internal" }),
    )
    .unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    for change in ["DELETE FROM audit", "UPDATE audit SET actor = 'nobody'"] {
        assert!(raw.execute(change, []).is_err(), "{change}");
    }
    let log = db.audit_log().unwrap();
    assert_eq!((log.len(), &*log[0].actor), (1, "user"));
}

#[test]
fn a_database_from_a_newer_version_is_refused() {
    let (_dir, path) = scratch();
    drop(Database::open(&path).unwrap());
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.pragma_update(None, "user_version", 999).unwrap();
    assert!(matches!(
        Database::open(&path),
        Err(StoreError::NewerVersion { .. })
    ));
}

fn key(letter: char) -> StructureKey {
    let part = |length| letter.to_string().repeat(length);
    format!("{}-{}SA-N", part(14), part(8)).parse().unwrap()
}

#[test]
fn a_rejected_structure_is_not_evaluated_again() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let mut computed = 0;
    let mut propose = |db: &Database, campaign: &str| match db
        .claim_candidate(campaign, &key('Q'), LONG)
        .unwrap()
    {
        Candidate::New(lease) => {
            computed += 1;
            db.reject_candidate(&lease, "clashes with residue 42")
                .unwrap();
            None
        }
        Candidate::Rejected { reason, .. } => Some(reason),
        other => panic!("{other:?}"),
    };
    assert_eq!(propose(&db, "one"), None);
    drop(db);
    let db = Database::open(&path).unwrap();
    assert_eq!(
        propose(&db, "one").as_deref(),
        Some("clashes with residue 42")
    );
    assert_eq!(
        propose(&db, "two"),
        None,
        "each campaign has its own ledger"
    );
    assert_eq!(computed, 2);
}

#[test]
fn a_structure_is_evaluated_by_one_agent_at_a_time() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let claim = |time| db.claim_candidate("one", &key('Q'), time).unwrap();
    let Candidate::New(first) = claim(SHORT) else {
        panic!()
    };
    assert!(matches!(claim(LONG), Candidate::InProgress));
    thread::sleep(SHORT);
    let Candidate::New(second) = claim(LONG) else {
        panic!("its evaluator is gone")
    };
    assert!(matches!(
        db.reject_candidate(&first, "late"),
        Err(StoreError::LeaseLost)
    ));
    db.accept_candidate(&second, "binds").unwrap();
    assert!(matches!(claim(LONG), Candidate::Accepted { reason, .. } if reason == "binds"));
}

#[test]
fn a_structure_key_has_one_spelling() {
    let good = "QQQQQQQQQQQQQQ-QQQQQQQQSA-N";
    assert_eq!(good.parse::<StructureKey>().unwrap().to_string(), good);
    for bad in [
        "",
        "CCO",
        "c1ccccc1",
        &good.to_lowercase(),
        &format!("{good} "),
        &good[..26],
    ] {
        assert!(bad.parse::<StructureKey>().is_err(), "{bad:?}");
    }
}

struct Listed(&'static str, Result<Option<&'static str>, &'static str>);

impl Reference for Listed {
    fn name(&self) -> &str {
        self.0
    }

    fn find(&self, _: &StructureKey) -> Result<Option<String>, String> {
        self.1
            .map(|found| found.map(Into::into))
            .map_err(Into::into)
    }
}

#[test]
fn a_known_structure_cannot_be_called_novel() {
    let (absent, down) = (Listed("A", Ok(None)), Listed("C", Err("timed out")));
    let known = Listed("B", Ok(Some("B-0001")));
    let check = |references: &[&dyn Reference]| check_novelty(&key('Q'), references);
    assert_eq!(
        check(&[&absent, &down, &known]),
        Novelty::Known {
            reference: "B".into(),
            record: "B-0001".into()
        }
    );
    assert_eq!(
        check(&[&absent]),
        Novelty::NotFound {
            searched: vec!["A".into()]
        }
    );
    // Silence is not evidence.
    assert!(matches!(check(&[&absent, &down]), Novelty::Unknown { .. }));
    assert!(matches!(check(&[]), Novelty::Unknown { .. }));
}

#[test]
fn a_database_from_an_older_version_is_brought_up_to_date() {
    let (dir, _) = scratch();
    let path = dir.path().join("old.db");
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(include_str!("../src/schema.sql"))
        .unwrap();
    raw.execute("INSERT INTO audit VALUES (1, 5, 'user', 'did', 'null')", [])
        .unwrap();
    raw.pragma_update(None, "user_version", 1).unwrap();
    drop(raw);
    for _ in 0..2 {
        let db = Database::open(&path).unwrap();
        assert_eq!(db.audit_log().unwrap().len(), 1);
        assert!(db.indexed_files().unwrap().is_empty());
    }
}

#[test]
fn a_job_can_be_looked_up_and_cancelled() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let id = db.add_job("fold", &json!({ "n": 1 })).unwrap();
    let new = db.job(id).unwrap().unwrap();
    assert_eq!((new.input, new.attempt), (json!({ "n": 1 }), 0));
    assert!(!new.is_cancelled && !new.is_held && new.result.is_none());

    let job = db.claim_job("fold", LONG).unwrap().unwrap();
    db.checkpoint_job(&job.lease, &json!("half")).unwrap();
    db.cancel_job(id).unwrap();
    let held = db.job(id).unwrap().unwrap();
    assert!(
        held.is_cancelled && held.is_held,
        "whoever holds it stops it"
    );
    assert_eq!(held.checkpoint, Some(json!("half")));

    db.finish_job(&job.lease, &json!("stopped")).unwrap();
    let done = db.job(id).unwrap().unwrap();
    assert_eq!((done.result, done.is_held), (Some(json!("stopped")), false));
    assert!(db.job(harness_store::Id::generate()).unwrap().is_none());
}

/// Otherwise something could still be running that nobody stops.
#[test]
fn a_cancelled_job_that_nobody_holds_is_still_handed_out() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let id = db.add_job("fold", &json!(null)).unwrap();
    db.cancel_job(id).unwrap();
    assert_eq!(db.claim_job("fold", LONG).unwrap().unwrap().id, id);
}

#[test]
fn a_finished_job_cannot_be_cancelled_any_more() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let id = db.add_job("fold", &json!(null)).unwrap();
    let job = db.claim_job("fold", LONG).unwrap().unwrap();
    db.finish_job(&job.lease, &json!("done")).unwrap();
    db.cancel_job(id).unwrap();
    assert!(!db.job(id).unwrap().unwrap().is_cancelled);
}

fn later() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    u64::try_from(since.unwrap().as_millis()).unwrap() + 60_000
}

#[test]
fn a_job_with_an_open_question_is_not_handed_out() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let (job, question) = db
        .add_held_job("fold", &json!(1), &json!("may it?"), later())
        .unwrap();
    let other = db.add_job("fold", &json!(2)).unwrap();
    assert_eq!(db.claim_job("fold", LONG).unwrap().unwrap().id, other);
    assert!(db.claim_job("fold", LONG).unwrap().is_none());

    drop(db);
    let db = Database::open(&path).unwrap();
    let open = db.open_questions().unwrap();
    assert_eq!((open.len(), open[0].id, open[0].job), (1, question, job));
    assert_eq!(
        (&open[0].request, open[0].granted),
        (&json!("may it?"), None)
    );
    db.answer_question(question, true).unwrap();
    assert!(db.open_questions().unwrap().is_empty());
    assert_eq!(db.questions_of(job).unwrap()[0].granted, Some(true));
    assert_eq!(db.claim_job("fold", LONG).unwrap().unwrap().id, job);
}

#[test]
fn only_the_first_answer_counts() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let held = db.add_held_job("fold", &json!(1), &json!(null), later());
    let (job, question) = held.unwrap();
    db.answer_question(question, false).unwrap();
    let again = db.answer_question(question, true);
    assert!(
        matches!(again, Err(StoreError::NoSuchQuestion(_))),
        "{again:?}"
    );
    assert_eq!(db.questions_of(job).unwrap()[0].granted, Some(false));
}

/// Someone has to write down how it ended.
#[test]
fn a_held_job_is_handed_out_if_it_is_cancelled_or_too_old() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    let held = db.add_held_job("fold", &json!(1), &json!(null), later());
    let (job, question) = held.unwrap();
    db.cancel_job(job).unwrap();
    let (old, old_question) = db.add_held_job("dock", &json!(1), &json!(null), 1).unwrap();
    assert!(db.open_questions().unwrap().is_empty());
    for question in [question, old_question] {
        assert!(db.answer_question(question, true).is_err());
    }
    assert_eq!(db.claim_job("fold", LONG).unwrap().unwrap().id, job);
    assert_eq!(db.claim_job("dock", LONG).unwrap().unwrap().id, old);
}

#[test]
fn only_the_holder_can_ask_about_a_job() {
    let (_dir, path) = scratch();
    let db = Database::open(&path).unwrap();
    db.add_job("fold", &json!(1)).unwrap();
    let old = db.claim_job("fold", Duration::ZERO).unwrap().unwrap();
    let new = db.claim_job("fold", LONG).unwrap().unwrap();
    let asked = db.hold_job(&old.lease, &json!(null), later());
    assert!(matches!(asked, Err(StoreError::LeaseLost)), "{asked:?}");
    assert!(db.questions_of(new.id).unwrap().is_empty());
    let question = db.hold_job(&new.lease, &json!(null), later()).unwrap();
    // It has given the job back, and nobody gets it before there is an answer.
    assert!(!db.job(new.id).unwrap().unwrap().is_held);
    assert!(db.claim_job("fold", LONG).unwrap().is_none());
    db.answer_question(question, true).unwrap();
    assert!(db.claim_job("fold", LONG).unwrap().is_some());
}
