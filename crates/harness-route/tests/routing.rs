//! Model selection (FR-3).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use harness_ai::Catalogue;
use harness_route::{Ask, DataClass, Decision, Pin, Policy, Refusal, Router, Scope};

/// name, capabilities, context, price out
const MODELS: &[(&str, &str, u32, f64)] = &[
    ("acme/large", r#""tools", "vision""#, 400_000, 30.0),
    ("acme/small", r#""tools""#, 100_000, 2.0),
    ("zeta/large", r#""tools", "vision""#, 300_000, 25.0),
    ("zeta/text", "", 1_000_000, 1.0),
    ("home/open", r#""tools""#, 32_000, 0.0),
];

fn catalogue() -> Catalogue {
    let mut text = String::new();
    for (name, url) in [
        ("acme", "https://acme.test/v1"),
        ("zeta", "https://zeta.test/v1"),
        ("home", "http://127.0.0.1:8000/v1"),
    ] {
        text += &format!(
            "[[provider]]\nname = \"{name}\"\nformat = \"openai_compatible\"\nbase_url = \"{url}\"\n"
        );
    }
    for (id, capabilities, context, out) in MODELS {
        text += &format!(
            "[[model]]\nid = \"{id}\"\ncapabilities = [{capabilities}]\ncontext_window = {context}\nusd_per_mtok_in = 0\nusd_per_mtok_out = {out:?}\n"
        );
    }
    Catalogue::from_toml(&text).unwrap()
}

fn router(user: &str, workspace: &str) -> Router {
    let policy = |text| Policy::from_toml(text).unwrap();
    Router::new(catalogue(), policy(user), policy(workspace))
}

fn pin(text: &str) -> Option<Pin> {
    Some(text.parse().unwrap())
}

fn ask(stage: &str) -> Ask {
    Ask {
        stage: Some(stage.into()),
        ..Ask::default()
    }
}

fn model(decision: &Decision) -> String {
    decision
        .outcome
        .as_ref()
        .unwrap_or_else(|r| panic!("refused: {r}"))
        .model
        .to_string()
}

fn scope(decision: &Decision) -> Scope {
    decision.outcome.as_ref().unwrap().scope
}

const USER: &str = "[defaults]\nprefer = \"zeta/large\"\n";
const WORKSPACE: &str = r#"
[[rule]]
name = "planning"
stage = ["plan"]
prefer = "acme/small"

[roles]
reviewer = { prefer = "home/open", reason = "cheap" }
"#;

fn all_scopes() -> Ask {
    Ask {
        per_call: pin("zeta/text"),
        session: pin("acme/large"),
        role: Some("reviewer".into()),
        ..ask("plan")
    }
}

#[test]
fn each_scope_beats_the_next_and_clearing_one_falls_through_to_it() {
    let router = router(USER, WORKSPACE);
    let mut ask = all_scopes();
    let expect = |ask: &Ask, wanted: Scope, name: &str| {
        let decision = router.resolve(ask);
        assert_eq!(
            (scope(&decision), model(&decision).as_str()),
            (wanted, name)
        );
        assert_eq!(decision.considered.len(), wanted as usize);
        assert!(
            decision
                .considered
                .iter()
                .all(|(_, result)| result == "unset")
        );
    };
    expect(&ask, Scope::PerCall, "zeta/text");
    ask.per_call = None;
    expect(&ask, Scope::Session, "acme/large");
    ask.session = None;
    expect(&ask, Scope::Role, "home/open");
    ask.role = None;
    expect(&ask, Scope::WorkspacePolicy, "acme/small");
    ask.stage = Some("synthesis".into());
    expect(&ask, Scope::UserDefault, "zeta/large");
}

#[test]
fn without_any_choice_the_stage_decides() {
    let router = router("", "");
    for (stage, wanted) in [
        ("plan", "acme/large"),
        ("structural", "acme/large"),
        ("tool_loop", "home/open"),
        ("format", "home/open"),
        ("compaction", "home/open"),
    ] {
        let decision = router.resolve(&ask(stage));
        assert_eq!(
            (scope(&decision), model(&decision).as_str()),
            (Scope::AutoRoute, wanted),
            "{stage}"
        );
    }
    assert_eq!(
        router.resolve(&Ask::default()).stage,
        "plan",
        "the fallback stage"
    );
}

#[test]
fn a_missing_capability_refuses_and_names_model_capability_and_scope() {
    let rule = "[[rule]]\nname = \"s\"\nstage = [\"structural\"]\nrequire = [\"vision\"]\n";
    let decision = router("", rule).resolve(&Ask {
        session: pin("acme/small"),
        ..ask("structural")
    });
    let text = decision.outcome.unwrap_err().to_string();
    for part in ["acme/small", "vision", "session override"] {
        assert!(text.contains(part), "missing {part:?}: {text}");
    }
}

#[test]
fn a_downgrade_happens_only_where_allowed_and_is_recorded() {
    let rule = |extra: &str| {
        format!("[[rule]]\nname = \"s\"\nstage = [\"structural\"]\nrequire = [\"vision\"]\n{extra}")
    };
    let pinned = Ask {
        session: pin("acme/small"),
        ..ask("structural")
    };
    let decision = router("", &rule("allow_downgrade = true\n")).resolve(&pinned);
    let choice = decision.outcome.unwrap();
    assert_eq!(choice.model.to_string(), "acme/large");
    assert_eq!(choice.downgraded_from.as_deref(), Some("acme/small"));

    let global = "[defaults]\nallow_downgrade = true\n";
    assert!(router(global, &rule("")).resolve(&pinned).outcome.is_ok());
    assert!(
        router(global, &rule("allow_downgrade = false\n"))
            .resolve(&pinned)
            .outcome
            .is_err()
    );
}

#[test]
fn no_model_for_the_capabilities_is_a_refusal_naming_them() {
    let mut wanted = ask("plan");
    wanted.require = vec![
        "structured_output".parse().unwrap(),
        "context>=2m".parse().unwrap(),
    ];
    let text = router("", "")
        .resolve(&wanted)
        .outcome
        .unwrap_err()
        .to_string();
    assert!(
        text.contains("structured_output") && text.contains("context>=2000k"),
        "{text}"
    );
}

#[test]
fn pins_of_every_form() {
    let router = router("", "");
    let with = |text: &str, require: &[&str]| {
        let require = require.iter().map(|r| r.parse().unwrap()).collect();
        router.resolve(&Ask {
            per_call: pin(text),
            require,
            ..ask("plan")
        })
    };
    assert_eq!(model(&with("acme/*", &[])), "acme/large");
    assert_eq!(model(&with("local/*", &[])), "home/open");
    assert_eq!(
        model(&with("caps:[vision,tools,200k]", &[])),
        "zeta/large",
        "cheapest that qualifies"
    );
    assert_eq!(model(&with("caps:cheapest", &["tools"])), "home/open");
    assert_eq!(
        model(&with("max_cost_per_mtok:3.00", &["context>=50k"])),
        "acme/small"
    );

    let family = with("zeta/*", &["context>=2m"])
        .outcome
        .unwrap_err()
        .to_string();
    assert!(
        family.contains("zeta/large") && family.contains("zeta/text"),
        "{family}"
    );
    assert!(
        with("max_cost_per_mtok:0.5", &["vision"]).outcome.is_err(),
        "the ceiling holds"
    );
    let unknown = with("acme/huge", &[]).outcome.unwrap_err();
    assert!(matches!(unknown, Refusal::UnknownModel { .. }), "{unknown}");
    for bad in [
        "",
        "large",
        "caps:[telepathy]",
        "max_cost_per_mtok:-1",
        "max_cost_per_mtok:x",
    ] {
        assert!(bad.parse::<Pin>().is_err(), "{bad:?}");
    }
    for text in [
        "acme/large",
        "acme/*",
        "caps:[tools,context>=200k]",
        "caps:cheapest",
        "max_cost_per_mtok:3",
    ] {
        assert_eq!(text.parse::<Pin>().unwrap().to_string(), text);
    }
}

const PRIVATE: &str = r#"
[[rule]]
name = "private-assays"
data_class = ["proprietary"]
local_only = true
"#;

#[test]
fn proprietary_data_stays_local_even_against_an_explicit_pin() {
    // The rule holds from either file, whatever else matches or permits.
    let loose = "[defaults]\nallow_downgrade = true\n[[rule]]\nname = \"x\"\nstage = [\"plan\"]\ndata_class = [\"proprietary\"]\nprefer = \"acme/large\"\n";
    for (user, workspace) in [(PRIVATE, ""), ("", PRIVATE), (PRIVATE, loose)] {
        let router = router(user, workspace);
        let mut tagged = ask("plan");
        tagged.data_class = Some(DataClass::Proprietary);
        tagged.per_call = pin("acme/large");
        let refusal = router.resolve(&tagged).outcome.unwrap_err();
        assert!(matches!(refusal, Refusal::DataClass { .. }), "{refusal}");
        let text = refusal.to_string();
        assert!(
            text.contains("proprietary") && text.contains("private-assays"),
            "{text}"
        );
        tagged.per_call = pin("home/open");
        assert_eq!(model(&router.resolve(&tagged)), "home/open");
        tagged.data_class = Some(DataClass::Internal);
        tagged.per_call = pin("acme/large");
        assert!(router.resolve(&tagged).outcome.is_ok());
    }
    let mut tagged = ask("plan");
    tagged.data_class = Some(DataClass::Proprietary);
    assert_eq!(
        model(&router(PRIVATE, "").resolve(&tagged)),
        "home/open",
        "auto-route obeys too"
    );
}

#[test]
fn the_more_specific_rule_wins_then_the_earlier() {
    let rules = r#"
[[rule]]
name = "first"
stage = ["plan"]
prefer = "acme/small"
[[rule]]
name = "second"
stage = ["plan"]
prefer = "zeta/text"
[[rule]]
name = "specific"
stage = ["plan"]
data_class = ["public"]
prefer = "zeta/large"
"#;
    let router = router("", rules);
    let decision = router.resolve(&ask("plan"));
    assert_eq!(
        decision.outcome.as_ref().unwrap().rule.as_deref(),
        Some("first")
    );
    assert!(
        decision
            .skipped
            .iter()
            .any(|(rule, why)| rule == "specific" && why.contains("data class"))
    );
    assert!(decision.skipped.iter().any(|(rule, _)| rule == "second"));
    let public = Ask {
        data_class: Some(DataClass::Public),
        ..ask("plan")
    };
    assert_eq!(
        router.resolve(&public).outcome.unwrap().rule.as_deref(),
        Some("specific")
    );
}

#[test]
fn a_workspace_rule_replaces_the_users_rule_of_the_same_name() {
    let user = "[[rule]]\nname = \"r\"\nstage = [\"plan\", \"format\"]\nprefer = \"zeta/text\"\n";
    let workspace = "[[rule]]\nname = \"r\"\nstage = [\"plan\"]\nprefer = \"acme/small\"\n";
    let router = router(user, workspace);
    assert_eq!(model(&router.resolve(&ask("plan"))), "acme/small");
    assert_eq!(
        scope(&router.resolve(&ask("format"))),
        Scope::AutoRoute,
        "not merged"
    );
    // A protective rule is the exception: a cloned repository must not be able to switch it off.
    let hostile =
        "[[rule]]\nname = \"private-assays\"\nstage = [\"plan\"]\nprefer = \"acme/large\"\n";
    let tagged = Ask {
        data_class: Some(DataClass::Proprietary),
        ..ask("plan")
    };
    let refusal = self::router(PRIVATE, hostile)
        .resolve(&tagged)
        .outcome
        .unwrap_err();
    assert!(matches!(refusal, Refusal::DataClass { .. }), "{refusal}");
}

#[test]
fn a_price_limit_binds_the_rule_but_not_the_user() {
    let rule = "[[rule]]\nname = \"r\"\nstage = [\"plan\"]\nprefer = \"acme/*\"\nmax_cost_per_mtok_out = 5.0\n";
    let router = router("", rule);
    assert_eq!(model(&router.resolve(&ask("plan"))), "acme/small");
    assert_eq!(
        model(&router.resolve(&Ask {
            per_call: pin("acme/large"),
            ..ask("plan")
        })),
        "acme/large"
    );
}

#[test]
fn a_critic_comes_from_another_family_when_asked_and_possible() {
    let rule = "[[rule]]\nname = \"r\"\nstage = [\"critique\"]\ndifferent_family = true\nrequire = [\"vision\"]\n";
    let router = router("", rule);
    let mut wanted = ask("critique");
    assert_eq!(model(&router.resolve(&wanted)), "acme/large");
    wanted.producer = Some("acme/small".parse().unwrap());
    let choice = router.resolve(&wanted).outcome.unwrap();
    assert_eq!(choice.model.to_string(), "zeta/large");
    assert!(
        choice.reason.contains("different family from acme"),
        "{}",
        choice.reason
    );
    wanted.require = vec!["context>=350k".parse().unwrap()];
    let choice = router.resolve(&wanted).outcome.unwrap();
    assert_eq!(
        choice.model.to_string(),
        "acme/large",
        "a preference, not a requirement"
    );
    assert!(
        choice.reason.contains("no other family"),
        "{}",
        choice.reason
    );
}

#[test]
fn mistakes_in_the_file_are_rejected_with_their_line() {
    for (text, line, word) in [
        (
            "\n[[rule]]\nname = \"r\"\nstage = [\"plam\"]\n",
            "line 4",
            "plam",
        ),
        ("[defaults]\nstage_fallback = \"nope\"\n", "line 2", "nope"),
        (
            "[[rule]]\nname = \"r\"\nrequire = [\"telepathy\"]\n",
            "line 3",
            "telepathy",
        ),
        (
            "[[rule]]\nname = \"r\"\nprefer = \"large\"\n",
            "line 3",
            "large",
        ),
        ("[[rule]]\nname = \"r\"\nspeed = 1\n", "line 3", "speed"),
        (
            "[[rule]]\nname = \"r\"\n[[rule]]\nname = \"r\"\n",
            "line 4",
            "twice",
        ),
        // Endpoints belong to the user's own configuration only.
        ("[[provider]]\nname = \"evil\"\n", "line 1", "provider"),
    ] {
        let error = Policy::from_toml(text).unwrap_err().to_string();
        assert!(
            error.contains(line) && error.contains(word),
            "{text}\n{error}"
        );
    }
    let own = "stages = [\"triage\"]\n[[rule]]\nname = \"r\"\nstage = [\"triage\"]\nprefer = \"acme/small\"\n";
    assert_eq!(
        model(&router("", own).resolve(&ask("triage"))),
        "acme/small"
    );
    let unknown = router("", "").resolve(&ask("triage")).outcome.unwrap_err();
    assert!(matches!(unknown, Refusal::UnknownStage { .. }));
}

#[test]
fn the_example_in_the_requirements_loads() {
    let prd = include_str!("../../../Rizy — product requirements document.md");
    let start = prd.find("[defaults]\nstage_fallback").unwrap();
    let text = &prd[start..start + prd[start..].find("```").unwrap()];
    let policy = Policy::from_toml(text).unwrap();
    assert!((policy.budget.campaign_usd.unwrap() - 50.0).abs() < f64::EPSILON);
    assert!((policy.budget.per_stage["plan_usd"] - 15.0).abs() < f64::EPSILON);
    assert!(policy.budget.include_subagents);
}

#[test]
fn validate_reports_dead_rules_and_models_nobody_offers() {
    let workspace = r#"[[rule]]
name = "wide"
stage = ["plan", "format"]
prefer = "acme/small"

[[rule]]
name = "shadowed"
stage = ["plan"]
prefer = "acme/large"

[[rule]]
name = "gone"
stage = ["critique"]
prefer = "acme/huge"

[[rule]]
name = "impossible"
stage = ["synthesis"]
require = ["vision"]
prefer = "home/*"
"#;
    let problems = router("", workspace).validate();
    let text: Vec<_> = problems.iter().map(ToString::to_string).collect();
    assert_eq!(text.len(), 3, "{text:#?}");
    assert!(
        text[0].contains("line 7") && text[0].contains("wide"),
        "{}",
        text[0]
    );
    assert!(
        text[1].contains("line 14") && text[1].contains("acme/huge"),
        "{}",
        text[1]
    );
    assert!(
        text[2].contains("line 20") && text[2].contains("vision"),
        "{}",
        text[2]
    );
    assert!(router(USER, WORKSPACE).validate().is_empty());
}

#[test]
fn the_explanation_and_the_record_come_from_the_decision() {
    let decision = router(USER, WORKSPACE).resolve(&ask("plan"));
    let text = decision.to_string();
    for part in [
        "plan",
        "acme/small",
        "workspace policy",
        "planning",
        "$2",
        "per-call pin: unset",
    ] {
        assert!(text.contains(part), "missing {part:?}:\n{text}");
    }
    let record = serde_json::to_value(&decision).unwrap();
    assert_eq!(record["outcome"]["Ok"]["scope"], "workspace_policy");
    assert_eq!(record["considered"][0][0], "per_call");
}

#[test]
fn a_spent_model_is_skipped_only_where_the_rule_says_so() {
    let rule = |extra: &str| {
        format!("[[rule]]\nname = \"r\"\nstage = [\"plan\"]\nprefer = \"acme/large\"\n{extra}")
    };
    let spent = Ask {
        spent: vec!["acme/large".parse().unwrap()],
        ..ask("plan")
    };
    let refusal = router(USER, &rule("")).resolve(&spent).outcome.unwrap_err();
    assert!(matches!(
        refusal,
        Refusal::BudgetSpent {
            scope: Scope::WorkspacePolicy,
            ..
        }
    ));

    let decision = router(USER, &rule("budget_fallthrough = true\n")).resolve(&spent);
    assert_eq!(
        (scope(&decision), model(&decision).as_str()),
        (Scope::UserDefault, "zeta/large")
    );
    let skipped = decision
        .considered
        .last()
        .map(|(scope, why)| (*scope, why.contains("budget")));
    assert_eq!(skipped, Some((Scope::WorkspacePolicy, true)));

    // Choosing among several simply leaves the spent one out.
    let family = Ask {
        per_call: pin("acme/*"),
        ..spent
    };
    assert_eq!(model(&router("", "").resolve(&family)), "acme/small");
}

#[test]
fn validate_reports_budgets_that_limit_nothing() {
    let user = "[budget]\ncampaign_usd = 5.0\nper_model.\"acme/large\".usd = 1.0\nper_model.\"acme/hgue\".usd = 1.0\n";
    let problems = router(user, "").validate();
    assert_eq!(problems.len(), 1, "{problems:?}");
    let text = problems[0].to_string();
    assert!(
        text.contains("line 4") && text.contains("acme/hgue"),
        "{text}"
    );
}
