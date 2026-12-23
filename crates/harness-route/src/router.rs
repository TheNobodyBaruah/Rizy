use crate::{
    Budget, DataClass, Need, Pin, Policy,
    policy::{Rule, STAGES},
};
use harness_ai::{Capability, Catalogue, ModelDescriptor, ModelId};
use serde::Serialize;
use std::fmt;

/// Who named the model, highest priority first (FR-3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// For one turn.
    PerCall,
    /// Until the session clears it.
    Session,
    /// Bound to an agent role.
    Role,
    /// The workspace's policy file.
    WorkspacePolicy,
    /// The user's own policy file.
    UserDefault,
    /// Nobody: the stage decides.
    AutoRoute,
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::PerCall => "per-call pin",
            Self::Session => "session override",
            Self::Role => "role binding",
            Self::WorkspacePolicy => "workspace policy",
            Self::UserDefault => "user default",
            Self::AutoRoute => "auto-route",
        })
    }
}

/// What a turn needs from a model.
#[derive(Clone, Debug, Default)]
pub struct Ask {
    /// The kind of work; the policy's fallback stage if absent.
    pub stage: Option<String>,
    /// How sensitive the session's data is.
    pub data_class: Option<DataClass>,
    /// What the model must offer. The matching rule can add to this.
    pub require: Vec<Need>,
    /// The user's choice for this turn.
    pub per_call: Option<Pin>,
    /// The user's choice for this session.
    pub session: Option<Pin>,
    /// The agent role that is asking.
    pub role: Option<String>,
    /// The model whose work is being reviewed.
    pub producer: Option<ModelId>,
    /// Models whose own budget cannot cover this request.
    pub spent: Vec<ModelId>,
}

/// The chosen model.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Choice {
    /// The model to call.
    pub model: ModelId,
    /// Who chose it.
    pub scope: Scope,
    /// The policy rule that named it.
    pub rule: Option<String>,
    /// Why this model, in one line.
    pub reason: String,
    /// What was asked for, if a rule's `allow_downgrade` replaced it. Show this to the user.
    pub downgraded_from: Option<String>,
    /// US dollars per million input tokens.
    pub usd_per_mtok_in: f64,
    /// US dollars per million output tokens.
    pub usd_per_mtok_out: f64,
}

/// A model that was considered and what kept it from being used.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Shortfall {
    /// The model.
    pub model: ModelId,
    /// Each unmet requirement.
    pub lacks: Vec<String>,
}

/// Why the turn must not run (FR-3.5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, thiserror::Error)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Refusal {
    /// The stage is neither built in nor declared in a policy file.
    #[error("unknown stage {stage:?}")]
    UnknownStage {
        /// The stage.
        stage: String,
    },
    /// No configured provider offers this model.
    #[error("{scope} names {model}, which no configured provider offers")]
    UnknownModel {
        /// The model.
        model: ModelId,
        /// Who named it.
        scope: Scope,
    },
    /// The data may only go to local models.
    #[error("the data class, not the router, blocked this: rule {rule:?} keeps {} data on local models, and {wanted} ({scope}) is not local",
        data_class.map_or("all".into(), |class| class.to_string()))]
    DataClass {
        /// What was asked for.
        wanted: String,
        /// Who asked for it.
        scope: Scope,
        /// The session's data class.
        data_class: Option<DataClass>,
        /// The rule that protects it.
        rule: String,
    },
    /// Every model that fits what was asked for has used up its budget.
    #[error(
        "{scope} asks for {wanted}, and the budget is spent for {}",
        join(models)
    )]
    BudgetSpent {
        /// What was asked for.
        wanted: String,
        /// Who asked for it.
        scope: Scope,
        /// The models.
        models: Vec<ModelId>,
    },
    /// No permitted model meets the requirements.
    #[error("{}", unmet(wanted, *scope, candidates))]
    Unmet {
        /// What was asked for.
        wanted: String,
        /// Who asked for it.
        scope: Scope,
        /// Every model that fits what was asked for, and what it lacks.
        candidates: Vec<Shortfall>,
    },
}

fn join(models: &[ModelId]) -> String {
    models
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn unmet(wanted: &str, scope: Scope, candidates: &[Shortfall]) -> String {
    let list: Vec<_> = candidates
        .iter()
        .map(|c| format!("{} lacks {}", c.model, c.lacks.join(", ")))
        .collect();
    if list.is_empty() {
        format!("no configured model matches {wanted} ({scope})")
    } else {
        format!(
            "no model qualifies for {wanted} ({scope}): {}",
            list.join("; ")
        )
    }
}

/// The outcome of one resolution and how it was reached.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Decision {
    /// The stage, after applying the fallback.
    pub stage: String,
    /// The session's data class.
    pub data_class: Option<DataClass>,
    /// Everything the model had to offer.
    pub require: Vec<Need>,
    /// The rule whose requirements applied, whoever chose the model.
    pub rule: Option<String>,
    /// Higher-priority scopes and why they did not decide.
    pub considered: Vec<(Scope, String)>,
    /// Policy rules that did not apply, and why.
    pub skipped: Vec<(String, String)>,
    /// The model, or why there is none.
    pub outcome: Result<Choice, Refusal>,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.outcome {
            Ok(choice) => {
                writeln!(f, "{}: {} ({})", self.stage, choice.model, choice.scope)?;
                writeln!(f, "  reason: {}", choice.reason)?;
                if let Some(wanted) = &choice.downgraded_from {
                    writeln!(f, "  downgraded from: {wanted}")?;
                }
                let (input, output) = (choice.usd_per_mtok_in, choice.usd_per_mtok_out);
                writeln!(f, "  price per million tokens: ${input} in, ${output} out")?;
            }
            Err(refusal) => writeln!(f, "{}: refused\n  {refusal}", self.stage)?,
        }
        if let Some(class) = self.data_class {
            writeln!(f, "  data class: {class}")?;
        }
        let needs: Vec<_> = self.require.iter().map(ToString::to_string).collect();
        let needs = if needs.is_empty() {
            "nothing".into()
        } else {
            needs.join(", ")
        };
        writeln!(f, "  required: {needs}")?;
        writeln!(f, "  rule: {}", self.rule.as_deref().unwrap_or("none"))?;
        for (scope, result) in &self.considered {
            writeln!(f, "  {scope}: {result}")?;
        }
        for (rule, why) in &self.skipped {
            writeln!(f, "  skipped rule {rule}: {why}")?;
        }
        Ok(())
    }
}

/// Which file something was read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The user's own policy file.
    User,
    /// The workspace's policy file.
    Workspace,
}

/// Something in a policy file that can never work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    /// The file.
    pub origin: Origin,
    /// Line in the file, from 1.
    pub line: usize,
    /// What is wrong.
    pub message: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// Chooses models.
#[derive(Clone, Debug)]
pub struct Router {
    catalogue: Catalogue,
    user: Policy,
    workspace: Policy,
}

/// What limits the choice, apart from the pin itself.
struct Limits<'a> {
    stage: &'a str,
    data_class: Option<DataClass>,
    needs: Vec<Need>,
    max_out: Option<f64>,
    /// The rule that keeps this data on local models.
    protected_by: Option<&'a str>,
    /// The vendor whose work is being reviewed.
    avoid: Option<&'a str>,
    spent: &'a [ModelId],
}

impl Router {
    /// Combines the configured models with the user's and the workspace's policy.
    #[must_use]
    pub fn new(mut catalogue: Catalogue, user: Policy, workspace: Policy) -> Self {
        let providers = &catalogue.providers;
        catalogue
            .models
            .retain(|model| providers.iter().any(|p| p.name == model.id.vendor()));
        Self {
            catalogue,
            user,
            workspace,
        }
    }

    /// The spending limits of both policy files. All of them apply.
    #[must_use]
    pub fn budgets(&self) -> [&Budget; 2] {
        [&self.user.budget, &self.workspace.budget]
    }

    /// Chooses a model, or refuses. Makes no network call.
    #[must_use]
    pub fn resolve(&self, ask: &Ask) -> Decision {
        let fallback = [&self.workspace, &self.user]
            .into_iter()
            .find_map(|policy| policy.defaults.stage_fallback.as_ref())
            .map_or(STAGES[0], |stage| stage.get_ref());
        let stage = ask.stage.as_deref().unwrap_or(fallback);
        let mut decision = Decision {
            stage: stage.into(),
            data_class: ask.data_class,
            require: ask.require.clone(),
            rule: None,
            considered: Vec::new(),
            skipped: Vec::new(),
            outcome: Err(Refusal::UnknownStage {
                stage: stage.into(),
            }),
        };
        if !self.user.has_stage(stage) && !self.workspace.has_stage(stage) {
            return decision;
        }

        let workspace = pick(
            &self.workspace.rules,
            stage,
            ask.data_class,
            &mut decision.skipped,
        );
        let (replaced, kept): (Vec<_>, Vec<_>) = self
            .user
            .rules
            .iter()
            .partition(|rule| self.is_replaced(rule));
        let mut user = pick(kept, stage, ask.data_class, &mut decision.skipped);
        for rule in replaced {
            decision
                .skipped
                .push((name(rule).into(), "replaced by the workspace's rule".into()));
        }
        if let (Some(theirs), Some(own)) = (workspace, user)
            && own.prefer.is_none()
        {
            let why = format!("the workspace's rule {} applies", name(theirs));
            decision.skipped.push((name(own).into(), why));
            user = None;
        }

        let role = ask.role.as_deref().and_then(|role| {
            self.workspace
                .roles
                .get(role)
                .or_else(|| self.user.roles.get(role))
        });
        let named = |rule: Option<&'_ Rule>, policy: &'_ Policy| {
            rule.and_then(|rule| rule.prefer.clone())
                .or_else(|| policy.defaults.prefer.clone())
                .map(toml::Spanned::into_inner)
        };
        let scopes = [
            (Scope::PerCall, ask.per_call.clone()),
            (Scope::Session, ask.session.clone()),
            (Scope::Role, role.map(|role| role.prefer.get_ref().clone())),
            (Scope::WorkspacePolicy, named(workspace, &self.workspace)),
            (Scope::UserDefault, named(user, &self.user)),
        ];
        // The rule that governs the turn, whoever chooses the model.
        let governing = workspace.or(user);
        decision.rule = governing.map(|rule| name(rule).into());
        let falls_through = governing.is_some_and(|rule| rule.budget_fallthrough);
        let asked = decision.require.clone();
        for (scope, pin) in scopes.into_iter().chain([(Scope::AutoRoute, None)]) {
            if pin.is_none() && scope != Scope::AutoRoute {
                decision.considered.push((scope, "unset".into()));
                continue;
            }
            // The user's rule applies as well if it is the one that names the model.
            let chose = match scope {
                Scope::WorkspacePolicy => workspace.filter(|rule| rule.prefer.is_some()),
                Scope::UserDefault => user.filter(|rule| rule.prefer.is_some()),
                _ => None,
            };
            decision.require.clone_from(&asked);
            for need in [governing, chose]
                .into_iter()
                .flatten()
                .flat_map(|rule| &rule.require)
            {
                if !decision.require.contains(need) {
                    decision.require.push(*need);
                }
            }
            let limits = Limits {
                stage,
                data_class: ask.data_class,
                needs: decision.require.clone(),
                // The rule's price limit binds the harness, not a choice the user made elsewhere.
                max_out: price(if scope == Scope::AutoRoute {
                    governing
                } else {
                    chose
                }),
                protected_by: self.protection(stage, ask.data_class),
                avoid: governing
                    .filter(|rule| rule.different_family)
                    .and(ask.producer.as_ref())
                    .map(ModelId::vendor),
                spent: &ask.spent,
            };
            let mut outcome = self.choose(pin.as_ref(), scope, limits, governing);
            if let Ok(choice) = &mut outcome {
                choice.rule = chose.map(|rule| name(rule).into());
                if let Some(why) = role.and_then(|role| role.reason.as_ref())
                    && scope == Scope::Role
                {
                    choice.reason = format!("{} ({why})", choice.reason);
                }
            }
            let spent = matches!(outcome, Err(Refusal::BudgetSpent { .. }));
            decision.outcome = outcome;
            if !(spent && falls_through) || scope == Scope::AutoRoute {
                break;
            }
            decision
                .considered
                .push((scope, "its budget is spent".into()));
        }
        decision
    }

    /// Applies one scope's pin, falling back only where a downgrade is allowed.
    fn choose(
        &self,
        pin: Option<&Pin>,
        scope: Scope,
        limits: Limits<'_>,
        governing: Option<&Rule>,
    ) -> Result<Choice, Refusal> {
        let downgrade = governing
            .and_then(|rule| rule.allow_downgrade)
            .or(self.workspace.defaults.allow_downgrade)
            .or(self.user.defaults.allow_downgrade)
            .unwrap_or(false);
        let mut downgraded_from = None;
        let (model, reason) = match (self.select(pin, scope, &limits), pin) {
            // A ceiling is a limit, so there is nothing to fall back to.
            (Err(refusal @ Refusal::Unmet { .. }), Some(wanted))
                if downgrade && !matches!(wanted, Pin::Ceiling(_)) =>
            {
                let limits = Limits {
                    max_out: price(governing),
                    ..limits
                };
                let Ok((model, why)) = self.select(None, scope, &limits) else {
                    return Err(refusal);
                };
                downgraded_from = Some(wanted.to_string());
                (model, format!("{refusal}; fell back to the {why}"))
            }
            (selected, _) => selected?,
        };
        Ok(Choice {
            model: model.id.clone(),
            scope,
            rule: None,
            reason,
            downgraded_from,
            usd_per_mtok_in: model.usd_per_mtok_in,
            usd_per_mtok_out: model.usd_per_mtok_out,
        })
    }

    /// Reports rules and pins that can never take effect with the configured models.
    #[must_use]
    pub fn validate(&self) -> Vec<Problem> {
        let (mut problems, mut budgets) = (Vec::new(), Vec::new());
        for (origin, policy, scope) in [
            (Origin::User, &self.user, Scope::UserDefault),
            (Origin::Workspace, &self.workspace, Scope::WorkspacePolicy),
        ] {
            let mut report = |span, message| {
                problems.push(Problem {
                    origin,
                    line: policy.line(&span),
                    message,
                });
            };
            for rule in &policy.rules {
                if origin == Origin::User && self.is_replaced(rule) {
                    continue;
                }
                if let Some(why) = self.never_applies(rule, &policy.rules) {
                    report(
                        rule.name.span(),
                        format!("rule {} never applies: {why}", name(rule)),
                    );
                    continue;
                }
                let Some(pin) = &rule.prefer else { continue };
                let limits = Limits {
                    stage: rule
                        .stage
                        .iter()
                        .flatten()
                        .next()
                        .map_or(STAGES[0], |s| s.get_ref()),
                    data_class: rule
                        .data_class
                        .as_ref()
                        .and_then(|all| all.first().copied()),
                    needs: rule.require.clone(),
                    max_out: rule
                        .max_cost_per_mtok_out
                        .as_ref()
                        .map(|usd| *usd.get_ref()),
                    protected_by: rule.local_only.then(|| name(rule)),
                    avoid: None,
                    spent: &[],
                };
                if let Err(refusal) = self.select(Some(pin.get_ref()), scope, &limits) {
                    report(pin.span(), format!("rule {}: {refusal}", name(rule)));
                }
            }
            for (model, line) in &policy.model_budgets {
                if !self
                    .catalogue
                    .models
                    .iter()
                    .any(|known| known.id.to_string() == *model)
                {
                    let message = format!(
                        "the budget for {model:?} limits nothing: no configured model has that name"
                    );
                    budgets.push(Problem {
                        origin,
                        line: *line,
                        message,
                    });
                }
            }
            let roles = policy
                .roles
                .values()
                .map(|role| (&role.prefer, Scope::Role));
            for (pin, scope) in roles.chain(policy.defaults.prefer.iter().map(|pin| (pin, scope))) {
                let limits = Limits {
                    stage: STAGES[0],
                    data_class: None,
                    needs: Vec::new(),
                    max_out: None,
                    protected_by: None,
                    avoid: None,
                    spent: &[],
                };
                if let Err(refusal) = self.select(Some(pin.get_ref()), scope, &limits) {
                    report(pin.span(), refusal.to_string());
                }
            }
        }
        problems.append(&mut budgets);
        problems.sort_by_key(|problem| (problem.origin == Origin::Workspace, problem.line));
        problems
    }

    fn is_replaced(&self, users: &Rule) -> bool {
        self.workspace
            .rules
            .iter()
            .any(|rule| name(rule) == name(users))
    }

    /// The rule that keeps this data local, from either file. It counts even if a workspace rule
    /// replaced it or a more specific one applies: otherwise a cloned repository could send the
    /// user's protected data elsewhere.
    fn protection(&self, stage: &str, class: Option<DataClass>) -> Option<&str> {
        let mut rules = self.user.rules.iter().chain(&self.workspace.rules);
        rules
            .find(|r| r.local_only && r.mismatch(stage, class).is_none())
            .map(name)
    }

    /// Tries `rule` against every possible request; returns why another always wins.
    fn never_applies(&self, rule: &Rule, rules: &[Rule]) -> Option<String> {
        let own = self
            .user
            .stages
            .iter()
            .chain(&self.workspace.stages)
            .map(String::as_str);
        let mut winner = None;
        for stage in STAGES.into_iter().chain(own) {
            for class in [None].into_iter().chain(DataClass::ALL.map(Some)) {
                if rule.mismatch(stage, class).is_some() {
                    continue;
                }
                // Protection holds whether or not the rule wins.
                if rule.local_only {
                    return None;
                }
                winner = pick(rules, stage, class, &mut Vec::new()).map(name);
                if winner == Some(name(rule)) {
                    return None;
                }
            }
        }
        Some(winner.map_or_else(
            || "it matches no stage or data class".into(),
            |winner| format!("rule {winner} always takes precedence"),
        ))
    }

    fn is_local(&self, model: &ModelDescriptor) -> bool {
        let mut providers = self.catalogue.providers.iter();
        providers.any(|p| p.name == model.id.vendor() && p.is_local())
    }

    fn select(
        &self,
        pin: Option<&Pin>,
        scope: Scope,
        limits: &Limits<'_>,
    ) -> Result<(&ModelDescriptor, String), Refusal> {
        let wanted = || pin.map_or_else(|| format!("stage {}", limits.stage), ToString::to_string);
        let fits = |model: &&ModelDescriptor| match pin {
            Some(Pin::Exact(id)) => model.id == *id,
            Some(Pin::Family(vendor)) => {
                model.id.vendor() == vendor || vendor == "local" && self.is_local(model)
            }
            Some(Pin::Capabilities(_) | Pin::Ceiling(_)) | None => true,
        };
        let mut members: Vec<_> = self.catalogue.models.iter().filter(fits).collect();
        if let (Some(Pin::Exact(id)), true) = (pin, members.is_empty()) {
            return Err(Refusal::UnknownModel {
                model: id.clone(),
                scope,
            });
        }
        if let (Some(rule), false) = (limits.protected_by, members.is_empty()) {
            members.retain(|model| self.is_local(model));
            if members.is_empty() {
                return Err(Refusal::DataClass {
                    wanted: wanted(),
                    scope,
                    data_class: limits.data_class,
                    rule: rule.into(),
                });
            }
        }
        if !members.is_empty() && members.iter().all(|model| limits.spent.contains(&model.id)) {
            let models = members.iter().map(|model| model.id.clone()).collect();
            return Err(Refusal::BudgetSpent {
                wanted: wanted(),
                scope,
                models,
            });
        }
        members.retain(|model| !limits.spent.contains(&model.id));
        let (mut qualified, mut candidates) = (Vec::new(), Vec::new());
        for model in members {
            let lacks = shortfall(model, pin, limits);
            if lacks.is_empty() {
                qualified.push(model);
            } else {
                candidates.push(Shortfall {
                    model: model.id.clone(),
                    lacks,
                });
            }
        }
        let mut note = String::new();
        if let (Some(vendor), false) = (limits.avoid, matches!(pin, Some(Pin::Exact(_)))) {
            if qualified.iter().any(|model| model.id.vendor() != vendor) {
                qualified.retain(|model| model.id.vendor() != vendor);
                note = format!(", from a different family from {vendor}");
            } else {
                note = format!("; no other family than {vendor} qualifies");
            }
        }
        let (bias, why) = match pin {
            Some(Pin::Capabilities(_)) => (Bias::Cheapest, "cheapest"),
            _ => bias(limits.stage),
        };
        // The first of equals wins, so the order in the file breaks ties.
        let best = qualified.iter().min_by(|a, b| {
            let (a, b) = (self.rank(bias, a), self.rank(bias, b));
            a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)).then(a.2.cmp(&b.2))
        });
        let Some(best) = best else {
            return Err(Refusal::Unmet {
                wanted: wanted(),
                scope,
                candidates,
            });
        };
        let reason = match pin {
            Some(Pin::Exact(_)) => "named exactly".into(),
            _ => format!(
                "{why} of {} qualifying for {}{note}",
                qualified.len(),
                wanted()
            ),
        };
        Ok((best, reason))
    }

    /// Lower is better.
    fn rank(&self, bias: Bias, model: &ModelDescriptor) -> ((bool, bool), f64, u32) {
        let lacks = |capability| !model.capabilities.contains(&capability);
        let price = model.usd_per_mtok_out;
        let (first, price) = match bias {
            Bias::Strongest => ((lacks(Capability::Reasoning), false), -price),
            Bias::Vision => ((lacks(Capability::Vision), false), -price),
            Bias::Local => ((lacks(Capability::Tools), !self.is_local(model)), price),
            Bias::Cheapest => ((false, false), price),
        };
        (first, price, u32::MAX - model.context_window)
    }
}

/// What a stage favours. Price stands in for strength until traces measure quality (FR-5).
#[derive(Clone, Copy)]
enum Bias {
    Strongest,
    Vision,
    Local,
    Cheapest,
}

fn bias(stage: &str) -> (Bias, &'static str) {
    match stage {
        "structural" => (Bias::Vision, "strongest vision model by price"),
        "tool_loop" => (Bias::Local, "local if possible, then cheapest,"),
        "format" | "compaction" => (Bias::Cheapest, "cheapest"),
        _ => (Bias::Strongest, "strongest by price"),
    }
}

fn shortfall(model: &ModelDescriptor, pin: Option<&Pin>, limits: &Limits<'_>) -> Vec<String> {
    let extra: &[Need] = if let Some(Pin::Capabilities(needs)) = pin {
        needs
    } else {
        &[]
    };
    let needs = limits
        .needs
        .iter()
        .chain(extra.iter().filter(|need| !limits.needs.contains(need)));
    let mut lacks: Vec<_> = needs
        .filter(|need| !need.is_met_by(model))
        .map(ToString::to_string)
        .collect();
    let highest = model.usd_per_mtok_in.max(model.usd_per_mtok_out);
    let ceiling = if let Some(Pin::Ceiling(usd)) = pin {
        Some(*usd)
    } else {
        None
    };
    for (price, limit) in [(model.usd_per_mtok_out, limits.max_out), (highest, ceiling)] {
        if let Some(limit) = limit.filter(|limit| price > *limit) {
            lacks.push(format!("a price within ${limit} (costs ${price})"));
        }
    }
    lacks
}

/// The matching rule that wins: the most specific, then the first. Records why others lost.
fn pick<'a>(
    rules: impl IntoIterator<Item = &'a Rule>,
    stage: &str,
    class: Option<DataClass>,
    skipped: &mut Vec<(String, String)>,
) -> Option<&'a Rule> {
    let mut best: Option<&Rule> = None;
    let mut lost = Vec::new();
    for rule in rules {
        if let Some(why) = rule.mismatch(stage, class) {
            skipped.push((name(rule).into(), why.into()));
        } else if best.is_none_or(|best| rule.specificity() > best.specificity()) {
            lost.extend(best.replace(rule));
        } else {
            lost.push(rule);
        }
    }
    if let Some(best) = best {
        for rule in lost {
            let tie = rule.specificity() == best.specificity();
            let why = if tie {
                "comes first"
            } else {
                "is more specific"
            };
            skipped.push((name(rule).into(), format!("{} {why}", name(best))));
        }
    }
    best
}

fn price(rule: Option<&Rule>) -> Option<f64> {
    Some(*rule?.max_cost_per_mtok_out.as_ref()?.get_ref())
}

fn name(rule: &Rule) -> &str {
    rule.name.get_ref()
}
