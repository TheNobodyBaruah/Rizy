//! Model choice per turn and budgets (FR-3.3, FR-3.5, FR-3.7, FR-3.9).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use harness_ai::{Content, Message};
use harness_core::{BudgetLimit, EventKind, Ledger, Outcome, RunOptions, route::Refusal};
use harness_ext::ToolOutput;
use std::sync::Arc;

fn models(rig: &Rig) -> Vec<String> {
    rig.provider
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| r.model.to_string())
        .collect()
}

fn calls() -> Step {
    Step::Calls(vec![("echo", n(1))])
}

#[tokio::test]
async fn a_pin_for_one_call_lasts_one_turn() {
    let mut rig = rig(vec![calls()], vec![echo()]);
    let pin = Some("acme/small".parse().unwrap());
    let options = RunOptions {
        pin,
        ..RunOptions::default()
    };
    rig.agent.run(Some("go".into()), options).await;
    assert_eq!(models(&rig), ["acme/small", "acme/large"]);
}

#[tokio::test]
async fn a_session_choice_made_during_a_batch_applies_to_the_next_turn() {
    let (tell, told) = std::sync::mpsc::channel::<harness_core::Handle>();
    let told = std::sync::Mutex::new(told);
    let switch = fake("switch", move |_, _| {
        let handle = told.lock().unwrap().try_recv().unwrap();
        handle
            .set_session_pin(Some("acme/small".parse().unwrap()))
            .unwrap();
        async { Ok(ToolOutput::text("switched")) }
    });
    let steps = vec![Step::Calls(vec![("switch", n(1)), ("echo", n(1))]), calls()];
    let mut rig = rig(steps, vec![switch, echo()]);
    tell.send(rig.handle.clone()).unwrap();
    rig.run("go").await;
    assert_eq!(models(&rig), ["acme/large", "acme/small", "acme/small"]);
    rig.handle.set_session_pin(None).unwrap();
    rig.run("again").await;
    assert_eq!(models(&rig)[3], "acme/large", "clearing it falls through");
}

#[tokio::test]
async fn the_decision_is_published_and_is_the_one_acted_on() {
    let mut rig = rig(vec![calls()], vec![echo()]);
    rig.run("go").await;
    let decided: Vec<_> = rig
        .drain()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::ModelResolved(decision) => Some(decision.outcome.unwrap().model.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(decided, models(&rig));
}

#[tokio::test]
async fn what_the_request_contains_decides_what_the_model_must_offer() {
    // An image and tools: no configured model accepts both, so nothing is sent.
    let mut rig = rig(vec![], vec![echo()]);
    let image = Content::Image {
        media_type: "image/png".into(),
        data: "AAAA".into(),
    };
    let prompt = Message::user(vec![image.clone()]);
    let report = rig.agent.run(Some(prompt), RunOptions::default()).await;
    let Outcome::Refused(refusal) = report.outcome else {
        panic!("{:?}", report.outcome)
    };
    assert!(refusal.to_string().contains("vision"), "{refusal}");
    assert_eq!(rig.provider.count(), 0);
    let events = rig.drain();
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ModelResolved(d) if d.outcome.is_err()))
    );
    assert_settled_once(&events);

    let mut rig = common::rig(vec![], vec![]);
    rig.agent
        .run(Some(Message::user(vec![image])), RunOptions::default())
        .await;
    assert_eq!(models(&rig), ["zeta/vision"]);
}

// Each scripted answer reports 1000 output tokens: $0.10 on acme/large, $0.01 on acme/small.
// With 1000 as the output limit, that is also what is set aside beforehand.
fn budgeted(steps: Vec<Step>, policy: &str) -> Rig {
    rig_with(steps, vec![echo()], policy, |config| {
        config.limits.max_output_tokens = 1000
    })
}

#[tokio::test]
async fn a_run_stops_before_it_would_exceed_the_budget() {
    let steps = (0..9).map(|_| calls()).collect();
    let mut rig = budgeted(steps, "[budget]\ncampaign_usd = 0.35\n");
    let report = rig
        .agent
        .run(Some("go".into()), RunOptions::default())
        .await;
    assert_eq!(
        report.outcome,
        Outcome::BudgetSpent {
            limit: BudgetLimit::Campaign
        }
    );
    assert_eq!(rig.provider.count(), 3);
    assert!(
        (report.spend.total_usd - 0.3).abs() < 1e-9,
        "{:?}",
        report.spend
    );
    assert!((report.spend.by_model["acme/large"] - 0.3).abs() < 1e-9);
    assert!((report.spend.by_stage["plan"] - 0.3).abs() < 1e-9);
    assert_valid(rig.agent.history());
}

#[tokio::test]
async fn a_stage_budget_stops_only_that_stage() {
    let policy = "[budget]\nper_stage.plan_usd = 0.15\n";
    let mut rig = budgeted(vec![calls(), calls()], policy);
    let limit = BudgetLimit::Stage("plan".into());
    assert_eq!(rig.run("go").await, Outcome::BudgetSpent { limit });
    assert_eq!(rig.provider.count(), 1);
    let mut other = rig_with(vec![calls()], vec![echo()], policy, |config| {
        config.limits.max_output_tokens = 1000;
        config.stage = Some("synthesis".into());
    });
    assert_eq!(other.run("go").await, Outcome::Done);
}

#[tokio::test]
async fn a_spent_model_is_refused_unless_the_rule_moves_on() {
    let policy = |extra: &str| {
        format!(
            "[budget]\nper_model.\"acme/large\".usd = 0.15\n[[rule]]\nname = \"r\"\nstage = [\"plan\"]\nprefer = \"acme/large\"\n{extra}"
        )
    };
    let mut rig = budgeted(vec![calls(), calls()], &policy(""));
    let Outcome::Refused(refusal) = rig.run("go").await else {
        panic!()
    };
    assert!(matches!(refusal, Refusal::BudgetSpent { .. }), "{refusal}");
    assert!(refusal.to_string().contains("acme/large"), "{refusal}");
    assert_eq!(rig.provider.count(), 1);

    let mut rig = budgeted(
        vec![calls(), calls()],
        &policy("budget_fallthrough = true\n"),
    );
    assert_eq!(rig.run("go").await, Outcome::Done);
    assert_eq!(models(&rig), ["acme/large", "acme/small", "acme/small"]);
}

#[tokio::test]
async fn children_spend_from_the_same_budget() {
    let ledger = Ledger::for_policy(&router("[budget]\ncampaign_usd = 0.25\n"));
    let run = |ledger: Arc<Ledger>| async {
        let mut rig = rig_with(vec![], vec![], "", |config| {
            config.limits.max_output_tokens = 1000;
            config.ledger = ledger;
        });
        rig.run("go").await
    };
    assert_eq!(run(ledger.clone()).await, Outcome::Done);
    assert_eq!(run(ledger.for_child()).await, Outcome::Done);
    assert!(matches!(
        run(ledger.for_child()).await,
        Outcome::BudgetSpent { .. }
    ));
    assert!((ledger.spend().total_usd - 0.2).abs() < 1e-9);

    let apart = Ledger::for_policy(&router(
        "[budget]\ncampaign_usd = 0.15\ninclude_subagents = false\n",
    ));
    assert_eq!(run(apart.for_child()).await, Outcome::Done);
    assert_eq!(run(apart.clone()).await, Outcome::Done);
}

#[test]
fn two_requests_at_once_cannot_share_the_last_dollar() {
    let ledger = Ledger::for_policy(&router("[budget]\ncampaign_usd = 1.0\n"));
    let model = "acme/large".parse().unwrap();
    let first = ledger.reserve(&model, "plan", 0.6).unwrap();
    assert_eq!(
        ledger.reserve(&model, "plan", 0.6).err(),
        Some(BudgetLimit::Campaign)
    );
    drop(first);
    let second = ledger
        .reserve(&model, "plan", 0.6)
        .expect("an unused reservation is returned");
    second.settle(0.1);
    assert!(ledger.reserve(&model, "plan", 0.9).is_ok());
}

#[tokio::test]
async fn an_answer_that_broke_off_still_costs_what_was_written() {
    // Providers that count as they go have reported next to nothing at this point.
    let long: &'static str = "x".repeat(2500).leak();
    let mut rig = budgeted(vec![Step::Cut(long)], "");
    let report = rig
        .agent
        .run(Some("go".into()), RunOptions::default())
        .await;
    assert!(
        (report.spend.total_usd - 0.1).abs() < 1e-9,
        "{:?}",
        report.spend
    );
}

#[test]
fn a_workspace_cannot_give_subagents_a_fresh_share_of_the_users_budget() {
    let user = "[budget]\ncampaign_usd = 1.0\n";
    let ledger = Ledger::for_policy(&router_with(user, "[budget]\ninclude_subagents = false\n"));
    let model = "acme/large".parse().unwrap();
    ledger
        .for_child()
        .reserve(&model, "plan", 0.9)
        .unwrap()
        .settle(0.9);
    let again = ledger.for_child().reserve(&model, "plan", 0.9);
    assert_eq!(again.err(), Some(BudgetLimit::Campaign));
    assert!((ledger.spend().total_usd - 0.9).abs() < 1e-9);
}

#[tokio::test(start_paused = true)]
async fn only_a_request_that_may_have_been_answered_is_charged() {
    for (error, usd) in [
        (harness_ai::ProviderError::Malformed("odd".into()), 0.0),
        (harness_ai::ProviderError::NoReply("timed out".into()), 0.1),
    ] {
        let mut rig = rig_with(vec![Step::Fail(error)], vec![], "", |config| {
            config.limits.max_output_tokens = 1000;
        });
        let report = rig
            .agent
            .run(Some("go".into()), RunOptions::default())
            .await;
        assert!((report.spend.total_usd - usd).abs() < 1e-9, "{:?}", report);
    }
}
