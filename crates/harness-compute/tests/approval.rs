//! Asking before spending (FR-7.5).
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{AskAbove, Ending, JobSpec, JobState, Jobs, Price, Question};
use harness_store::Id;
use serde_json::json;
use std::{
    collections::BTreeMap,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::time::{sleep, timeout};

const HOUR: Duration = Duration::from_secs(3600);

/// A job that takes no time but could take this long.
fn long(time: Duration) -> JobSpec {
    let mut spec = spec("true");
    spec.needs.time = time;
    spec
}

fn local(site: &Site) -> Arc<Jobs> {
    site.jobs(site.local(Arc::new(Open)))
}

fn cloud(site: &Site, price: Price, reclaims: fn(u32) -> bool) -> Arc<Cloud> {
    let mut cloud = Cloud::new(site.content.clone());
    cloud.reclaims = reclaims;
    *cloud.price.lock().unwrap() = price;
    Arc::new(cloud)
}

fn question(jobs: &Jobs, id: Id) -> Option<Question> {
    match jobs.status(id).unwrap().state {
        JobState::NeedsApproval { question, .. } => Some(question),
        _ => None,
    }
}

/// Gives the jobs time to do what they must not do.
async fn work_for_a_while(jobs: &Arc<Jobs>) {
    let worked = timeout(Duration::from_millis(1200), Arc::clone(jobs).work()).await;
    assert!(worked.is_err(), "{worked:?}");
}

/// Works until a job needs an answer.
async fn work_until_asked(jobs: &Arc<Jobs>, id: Id) -> Question {
    let asked = async {
        loop {
            if let Some(question) = question(jobs, id) {
                return question;
            }
            let state = jobs.status(id).unwrap().state;
            assert!(!matches!(state, JobState::Ended(_)), "{state:?}");
            sleep(Duration::from_millis(5)).await;
        }
    };
    let asked = timeout(Duration::from_secs(60), asked);
    tokio::select! {
        question = asked => question.expect("it never asked"),
        stopped = Arc::clone(jobs).work() => panic!("{stopped:?}"),
    }
}

#[tokio::test]
async fn a_job_over_budget_pauses_rather_than_running() {
    let site = Site::new();
    let jobs = local(&site);
    let id = jobs.submit(long(2 * HOUR)).await.unwrap();
    // It is asked at once, and not only when a place is free.
    let asked = question(&jobs, id).unwrap();
    assert_eq!(asked.expense.time, 2 * HOUR);
    assert_eq!(asked.expense.micro_usd, Some(0));
    work_for_a_while(&jobs).await;
    assert_eq!(question(&jobs, id).unwrap(), asked);
    assert_eq!(site.notes.actions(), ["approval_requested"]);
    site.approver().decide(asked.id, true).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
    assert_eq!(
        site.notes.actions(),
        [
            "approval_requested",
            "approval_granted",
            "job_started",
            "job_finished"
        ]
    );
}

#[tokio::test]
async fn the_pause_survives_a_restart() {
    let site = Site::new();
    let id = local(&site).submit(long(2 * HOUR)).await.unwrap();
    let jobs = local(&site);
    work_for_a_while(&jobs).await;
    let asked = question(&jobs, id).unwrap();
    // The answer survives one too.
    site.approver().decide(asked.id, true).unwrap();
    let jobs = local(&site);
    assert_eq!(jobs.status(id).unwrap().state, JobState::Waiting);
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
}

#[tokio::test]
async fn in_unattended_mode_a_job_is_held_and_reported() {
    let site = Site::new();
    let jobs = local(&site);
    let mut held = Vec::new();
    // More than may run at the same time: they must not take the places of others.
    for _ in 0..3 {
        held.push(jobs.submit(long(2 * HOUR)).await.unwrap());
    }
    let other = jobs.submit(long(HOUR)).await.unwrap();
    assert_eq!(finish(&jobs, other).await.ending, Ending::Succeeded);
    work_for_a_while(&jobs).await;
    let pending = site.approver().pending().unwrap();
    let pending: Vec<_> = pending.iter().map(|question| question.job).collect();
    assert_eq!(pending, held);
}

#[tokio::test]
async fn the_limits_are_exact() {
    let minutes = |minutes: u64| Duration::from_secs(60 * minutes);
    let cent = Price::AtMost { micro_usd: 10_000 };
    let some = AskAbove {
        micro_usd: 30_000,
        ..AskAbove::default()
    };
    let none = AskAbove::default();
    for (price, limit, time, chunks, asks) in [
        (Price::Free, none, HOUR, None, false),
        (
            Price::Free,
            none,
            HOUR + Duration::from_millis(1),
            None,
            true,
        ),
        (Price::Free, none, minutes(30), Some(2), false),
        (Price::Free, none, minutes(30), Some(3), true),
        (Price::AtMost { micro_usd: 0 }, none, HOUR, None, false),
        (Price::AtMost { micro_usd: 1 }, none, minutes(1), None, true),
        (cent, some, minutes(1), Some(3), false),
        (cent, some, minutes(1), Some(4), true),
        (
            Price::AtMost {
                micro_usd: u64::MAX,
            },
            some,
            minutes(1),
            Some(4),
            true,
        ),
        (Price::Unknown, some, minutes(1), None, true),
    ] {
        let mut site = Site::new();
        site.ask_above = limit;
        let jobs = site.jobs_with(cloud(&site, price, |_| false));
        let mut spec = long(time);
        spec.chunks = chunks;
        let id = jobs.submit(spec).await.unwrap();
        let asked = question(&jobs, id);
        assert_eq!(asked.is_some(), asks, "{price:?} {time:?} {chunks:?}");
        if price == Price::Unknown {
            assert_eq!(asked.unwrap().expense.micro_usd, None);
        }
    }
}

#[tokio::test]
async fn a_no_ends_the_job_before_it_starts() {
    let site = Site::new();
    let jobs = local(&site);
    let id = jobs.submit(long(2 * HOUR)).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    site.approver().decide(asked.id, false).unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::NotApproved, 0));
    assert_eq!(
        site.notes.actions(),
        ["approval_requested", "approval_refused", "job_finished"]
    );
}

#[tokio::test]
async fn a_held_job_can_be_cancelled_or_expire_and_a_late_yes_starts_nothing() {
    let site = Site::new();
    let cloud = cloud(&site, Price::Unknown, |_| false);
    let jobs = site.jobs_with(cloud.clone());
    let cancelled = jobs.submit(long(HOUR)).await.unwrap();
    let mut short = long(Duration::from_millis(500));
    short.expires_after = short.needs.time;
    let expired = jobs.submit(short).await.unwrap();
    let questions = [cancelled, expired].map(|id| question(&jobs, id).unwrap());
    jobs.cancel(cancelled).unwrap();
    sleep(Duration::from_millis(600)).await;
    for question in questions {
        assert!(site.approver().decide(question.id, true).is_err());
    }
    assert_eq!(finish(&jobs, cancelled).await.ending, Ending::Cancelled);
    assert_eq!(finish(&jobs, expired).await.ending, Ending::Expired);
    assert!(cloud.fetched.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_first_decision_counts() {
    let site = Site::new();
    let jobs = local(&site);
    let id = jobs.submit(long(2 * HOUR)).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    site.approver().decide(asked.id, false).unwrap();
    assert!(site.approver().decide(asked.id, true).is_err());
    assert!(!site.notes.actions().contains(&"approval_granted".into()));
    assert_eq!(finish(&jobs, id).await.ending, Ending::NotApproved);
}

#[tokio::test]
async fn a_decision_that_cannot_be_audited_does_not_count() {
    let mut site = Site::new();
    site.notes = Arc::new(Notes {
        rejects: Some("approval_granted"),
        ..Notes::default()
    });
    let jobs = local(&site);
    let id = jobs.submit(long(2 * HOUR)).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    let error = site.approver().decide(asked.id, true).unwrap_err();
    assert!(error.to_string().contains("audit log"), "{error}");
    work_for_a_while(&jobs).await;
    assert_eq!(question(&jobs, id), Some(asked));
}

#[tokio::test]
async fn a_question_that_cannot_be_audited_ends_the_job() {
    let mut site = Site::new();
    site.notes = Arc::new(Notes {
        rejects: Some("approval_requested"),
        ..Notes::default()
    });
    let jobs = local(&site);
    let error = jobs.submit(long(2 * HOUR)).await.unwrap_err();
    assert!(error.to_string().contains("audit log"), "{error}");
    assert!(site.approver().pending().unwrap().is_empty());
}

/// Lost computers have to be paid too.
#[tokio::test]
async fn it_asks_again_before_it_costs_more_than_was_approved() {
    for granted in [true, false] {
        let site = Site::new();
        let price = Price::AtMost { micro_usd: 1000 };
        let cloud = cloud(&site, price, |launch| launch == 2);
        let jobs = site.jobs_with(cloud.clone());
        let id = jobs.submit(spring(&site, Some(3), "0.02")).await.unwrap();
        let asked = question(&jobs, id).unwrap();
        assert_eq!(asked.expense.micro_usd, Some(3000));
        site.approver().decide(asked.id, true).unwrap();

        let asked = work_until_asked(&jobs, id).await;
        assert_eq!(asked.expense.micro_usd, Some(4000));
        assert_eq!(asked.expense.spent_micro_usd, Some(3000));
        let jobs = site.jobs_with(cloud.clone());
        work_for_a_while(&jobs).await;
        assert_eq!(cloud.fetched.lock().unwrap().len(), 3, "it went on");
        assert!(cloud.is_empty(), "something still costs money");
        let state = jobs.status(id).unwrap().state;
        assert!(matches!(
            state,
            JobState::NeedsApproval {
                finished_chunks: 2,
                ..
            }
        ));

        site.approver().decide(asked.id, granted).unwrap();
        let end = finish(&jobs, id).await;
        let expected = match granted {
            true => (Ending::Succeeded, 3, 4),
            false => (Ending::NotApproved, 2, 3),
        };
        assert_eq!(
            (end.ending.clone(), end.finished_chunks, end.launches),
            expected
        );
        assert!(end.outputs.contains_key("2/path"), "{end:?}");
    }
}

#[tokio::test]
async fn a_cheap_job_asks_once_interruptions_make_it_expensive() {
    let mut site = Site::new();
    site.ask_above.micro_usd = 2500;
    let price = Price::AtMost { micro_usd: 1000 };
    let cloud = cloud(&site, price, |launch| launch == 1);
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(spring(&site, Some(2), "0.02")).await.unwrap();
    assert_eq!(question(&jobs, id), None);
    let asked = work_until_asked(&jobs, id).await;
    assert_eq!(asked.expense.micro_usd, Some(3000));
    assert_eq!(cloud.fetched.lock().unwrap().len(), 2);
}

/// Closing Rizy is normal, and here it costs nothing.
#[tokio::test]
async fn an_approved_job_that_costs_nothing_does_not_ask_again() {
    let site = Site::new();
    let cloud = cloud(&site, Price::Free, |launch| launch < 4);
    let jobs = site.jobs_with(cloud.clone());
    let mut spec = spring(&site, Some(2), "0.02");
    spec.needs.time = HOUR;
    let id = jobs.submit(spec).await.unwrap();
    site.approver()
        .decide(question(&jobs, id).unwrap().id, true)
        .unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 5));
}

#[tokio::test]
async fn a_price_that_went_up_needs_a_new_answer() {
    for dearer in [Price::AtMost { micro_usd: 1001 }, Price::Unknown] {
        let site = Site::new();
        let cloud = cloud(&site, Price::AtMost { micro_usd: 1000 }, |_| false);
        let jobs = site.jobs_with(cloud.clone());
        let id = jobs.submit(long(HOUR)).await.unwrap();
        let first = question(&jobs, id).unwrap();
        *cloud.price.lock().unwrap() = dearer;
        site.approver().decide(first.id, true).unwrap();
        let second = work_until_asked(&jobs, id).await;
        assert_ne!(first.id, second.id);
        assert!(cloud.fetched.lock().unwrap().is_empty());
        site.approver().decide(second.id, true).unwrap();
        assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
    }
}

/// Written before there were questions, or by a Rizy with other limits.
#[tokio::test]
async fn a_waiting_job_that_nobody_was_asked_about_is_checked_before_it_starts() {
    let site = Site::new();
    let jobs = local(&site);
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let at_ms = u64::try_from(since.unwrap().as_millis()).unwrap();
    let old = json!({ "spec": long(2 * HOUR), "at_ms": at_ms });
    let id = site.database().add_job("job:local", &old).unwrap();
    let asked = work_until_asked(&jobs, id).await;
    work_for_a_while(&jobs).await;
    assert_eq!(site.notes.actions(), ["approval_requested"]);
    site.approver().decide(asked.id, true).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
}

#[tokio::test]
async fn the_audit_log_says_what_was_asked() {
    let site = Site::new();
    let price = Price::AtMost { micro_usd: 1000 };
    let jobs = site.jobs_with(cloud(&site, price, |_| false));
    let mut spec = long(HOUR);
    spec.chunks = Some(2);
    spec.args = vec!["what the user pasted".into()];
    let id = jobs.submit(spec).await.unwrap();
    let entries = site.notes.entries.lock().unwrap();
    let (action, detail) = &entries[0];
    assert_eq!(action, "approval_requested");
    let id = id.to_string();
    let expected = BTreeMap::from([
        ("job", json!(id)),
        ("backend", json!("cloud")),
        ("seconds", json!(7200)),
        ("micro_usd", json!(2000)),
        ("spent_micro_usd", json!(0)),
        ("launches", json!(2)),
    ]);
    for (name, value) in expected {
        assert_eq!(detail[name], value, "{name}");
    }
    assert!(!detail.to_string().contains("pasted"));
}

#[test]
fn an_expense_can_be_read() {
    let text = |minutes: u64, micro_usd, spent_micro_usd, launches| {
        let time = Duration::from_secs(60 * minutes);
        let expense = harness_compute::Expense {
            time,
            micro_usd,
            spent_micro_usd,
            launches,
        };
        expense.to_string()
    };
    assert_eq!(
        text(90, Some(0), Some(0), 1),
        "it can compute for 90 minutes and costs nothing"
    );
    assert_eq!(
        text(600, Some(5_000_001), Some(0), 1),
        "it can compute for 10 hours and cost up to 5.01 USD"
    );
    assert_eq!(
        text(120, Some(4_000_000), Some(3_000_000), 4),
        "it can compute for 2 hours and cost up to 4.00 USD, of which up to 3.00 USD are spent"
    );
    assert_eq!(
        text(1, None, Some(0), 1),
        "it can compute for 1 minute, and nobody knows what it costs (up to 1 start)"
    );
    assert_eq!(
        text(1, None, None, 3),
        "it can compute for 1 minute, and nobody knows what it costs (up to 3 starts)"
    );
}

/// Without an amount, a yes covers a number of starts.
#[tokio::test]
async fn a_yes_to_an_unknown_price_does_not_cover_more_starts() {
    let site = Site::new();
    let cloud = cloud(&site, Price::Unknown, |launch| launch == 2);
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(spring(&site, Some(3), "0.02")).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    assert_eq!((asked.expense.launches, asked.expense.micro_usd), (3, None));
    site.approver().decide(asked.id, true).unwrap();
    let again = work_until_asked(&jobs, id).await;
    assert_ne!(again.id, asked.id);
    assert_eq!((again.expense.launches, again.expense.micro_usd), (4, None));
    assert_eq!(cloud.fetched.lock().unwrap().len(), 3);
    site.approver().decide(again.id, true).unwrap();
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 4));
}

/// The sum would look complete, but it is not.
#[tokio::test]
async fn what_was_spent_at_an_unknown_price_is_not_hidden() {
    let site = Site::new();
    let cloud = cloud(&site, Price::Unknown, |launch| launch == 1);
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(spring(&site, Some(1), "0.02")).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    assert_eq!(asked.expense.spent_micro_usd, Some(0));
    site.approver().decide(asked.id, true).unwrap();
    *cloud.price.lock().unwrap() = Price::AtMost { micro_usd: 1000 };
    // The price became known before the first start, so this is still covered and can be counted.
    let known = work_until_asked(&jobs, id).await;
    assert_eq!(known.expense.spent_micro_usd, Some(1000));

    *cloud.price.lock().unwrap() = Price::Unknown;
    let id = jobs.submit(spring(&site, Some(1), "0.02")).await.unwrap();
    site.approver()
        .decide(question(&jobs, id).unwrap().id, true)
        .unwrap();
    let unknown = work_until_asked(&jobs, id).await;
    assert_eq!(unknown.expense.spent_micro_usd, None);
    *cloud.price.lock().unwrap() = Price::AtMost { micro_usd: 1000 };
    let jobs = site.jobs_with(cloud.clone());
    site.approver().decide(unknown.id, true).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
}

/// Every start counts, not only the first.
#[tokio::test]
async fn a_job_that_has_begun_is_asked_about_if_the_limit_is_lowered() {
    let mut site = Site::new();
    site.ask_above.time = 2 * HOUR;
    let cloud = cloud(&site, Price::Free, |_| false);
    let mut spec = spring(&site, Some(3), "0.3");
    spec.needs.time = HOUR / 2;
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(spec).await.unwrap();
    work_until_chunk(&jobs, id, 1).await;
    drop(jobs);
    site.ask_above = AskAbove::default();
    let jobs = site.jobs_with(cloud.clone());
    let asked = work_until_asked(&jobs, id).await;
    assert_eq!(asked.expense.time, HOUR / 2 * 3);
    assert!(cloud.is_empty(), "something still runs");
    site.approver().decide(asked.id, true).unwrap();
    assert_eq!(finish(&jobs, id).await.ending, Ending::Succeeded);
}

/// The yes was for work, not for asking whether there is a free computer.
#[tokio::test]
async fn a_start_that_did_not_happen_uses_up_no_approval_and_costs_nothing() {
    let site = Site::new();
    let cloud = cloud(&site, Price::Unknown, |_| false);
    cloud.is_full.store(6, Ordering::SeqCst);
    let jobs = site.jobs_with(cloud.clone());
    let id = jobs.submit(script("sleep 1")).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    assert!(asked.expense.launches < 6, "{asked:?}");
    site.approver().decide(asked.id, true).unwrap();
    let waits = async {
        loop {
            let status = jobs.status(id).unwrap();
            assert!(!matches!(status.state, JobState::Ended(_)), "{status:?}");
            if let Some(reason) = status.waits_because {
                assert_eq!(status.state, JobState::Waiting);
                return reason;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    let reason = tokio::select! {
        reason = waits => reason,
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    };
    assert_eq!(reason, "all computers are taken");
    // As soon as it runs, this is not true any more.
    let runs = async {
        loop {
            let status = jobs.status(id).unwrap();
            if let JobState::Running { launches, .. } = status.state {
                assert_eq!(launches, 1);
                if status.waits_because.is_none() {
                    return;
                }
            }
            assert!(!matches!(status.state, JobState::Ended(_)), "{status:?}");
            sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::select! {
        () = runs => {}
        stopped = Arc::clone(&jobs).work() => panic!("{stopped:?}"),
    }
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
    assert_eq!(cloud.is_full.load(Ordering::SeqCst), 0);
    assert_eq!(jobs.status(id).unwrap().waits_because, None);
    assert_eq!(jobs.decisions(id).unwrap().len(), 1, "it asked again");
}

#[tokio::test]
async fn a_start_that_did_not_happen_is_not_booked() {
    let site = Site::new();
    let price = Price::AtMost { micro_usd: 1000 };
    let cloud = cloud(&site, price, |_| false);
    cloud.is_full.store(3, Ordering::SeqCst);
    let jobs = site.jobs_with(cloud);
    let id = jobs.submit(spec("true")).await.unwrap();
    let asked = question(&jobs, id).unwrap();
    assert_eq!(asked.expense.micro_usd, Some(1000));
    site.approver().decide(asked.id, true).unwrap();
    // It would ask again if more than that was spent.
    let end = finish(&jobs, id).await;
    assert_eq!((end.ending, end.launches), (Ending::Succeeded, 1));
}
