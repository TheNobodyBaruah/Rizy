use crate::{Need, Pin};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    ops::Range,
    str::FromStr,
};
use toml::Spanned;

/// The stages every installation has (FR-3.2). A policy file adds its own with `stages = [...]`.
pub const STAGES: [&str; 7] = [
    "plan",
    "synthesis",
    "critique",
    "structural",
    "tool_loop",
    "format",
    "compaction",
];

/// How sensitive the data in a session is, from least to most.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DataClass {
    /// Already published.
    Public,
    /// Not secret, but not published.
    Internal,
    /// Owned by the user's employer or a partner.
    Proprietary,
}

impl DataClass {
    pub(crate) const ALL: [Self; 3] = [Self::Public, Self::Internal, Self::Proprietary];
}

impl fmt::Display for DataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

impl FromStr for DataClass {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let known = Self::ALL
            .into_iter()
            .find(|class| class.to_string() == text);
        known.ok_or_else(|| "expected public, internal or proprietary".into())
    }
}

/// Why a policy file was rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {message}")]
pub struct PolicyError {
    /// Line in the file, from 1.
    pub line: usize,
    /// What is wrong there.
    pub message: String,
}

/// One policy file. The user's own and the workspace's have the same form.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// Spending limits, which the kernel enforces (FR-3.9).
    pub budget: Budget,
    pub(crate) stages: Vec<String>,
    pub(crate) defaults: Defaults,
    pub(crate) rules: Vec<Rule>,
    pub(crate) roles: BTreeMap<String, Role>,
    /// Models with a budget of their own, and where that is.
    pub(crate) model_budgets: Vec<(String, usize)>,
    /// Where each line starts.
    lines: Vec<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    stages: Vec<String>,
    #[serde(default)]
    defaults: Defaults,
    #[serde(default)]
    rule: Vec<Rule>,
    #[serde(default)]
    budget: Budget,
    #[serde(default)]
    roles: BTreeMap<String, Role>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Defaults {
    pub stage_fallback: Option<Spanned<String>>,
    pub allow_downgrade: Option<bool>,
    pub prefer: Option<Spanned<Pin>>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub name: Spanned<String>,
    pub stage: Option<Vec<Spanned<String>>>,
    pub data_class: Option<Vec<DataClass>>,
    #[serde(default)]
    pub require: Vec<Need>,
    pub prefer: Option<Spanned<Pin>>,
    pub max_cost_per_mtok_out: Option<Spanned<f64>>,
    pub allow_downgrade: Option<bool>,
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub different_family: bool,
    #[serde(default)]
    pub budget_fallthrough: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    pub prefer: Spanned<Pin>,
    pub reason: Option<String>,
}

/// Spending limits in US dollars.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// For the whole campaign.
    pub campaign_usd: Option<f64>,
    /// By stage; keys are the stage's name followed by `_usd`.
    pub per_stage: BTreeMap<String, f64>,
    /// By model.
    pub per_model: BTreeMap<String, ModelBudget>,
    /// Whether subagents spend from the same budget.
    pub include_subagents: bool,
}

impl Default for Budget {
    fn default() -> Self {
        Self {
            campaign_usd: None,
            per_stage: BTreeMap::new(),
            per_model: BTreeMap::new(),
            include_subagents: true,
        }
    }
}

/// The limit for one model.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelBudget {
    /// US dollars.
    pub usd: f64,
}

impl Rule {
    /// Why the rule does not apply, or `None` if it does.
    pub fn mismatch(&self, stage: &str, class: Option<DataClass>) -> Option<&'static str> {
        if self
            .stage
            .as_ref()
            .is_some_and(|all| all.iter().all(|s| s.get_ref() != stage))
        {
            Some("stage does not match")
        } else if self
            .data_class
            .as_ref()
            .is_some_and(|all| class.is_none_or(|c| !all.contains(&c)))
        {
            Some("data class does not match")
        } else {
            None
        }
    }

    pub fn specificity(&self) -> usize {
        usize::from(self.stage.is_some()) + usize::from(self.data_class.is_some())
    }
}

impl Policy {
    /// Reads a policy file.
    ///
    /// # Errors
    /// Returns the first mistake with its line. Keep using the previous policy in that case.
    pub fn from_toml(text: &str) -> Result<Self, PolicyError> {
        let breaks = text.match_indices('\n').map(|(at, _)| at + 1);
        let mut policy = Self {
            lines: std::iter::once(0).chain(breaks).collect(),
            ..Self::default()
        };
        let File {
            stages,
            defaults,
            rule,
            budget,
            roles,
        } = toml::from_str(text).map_err(|error| {
            policy.error(error.span().unwrap_or_default(), error.message().into())
        })?;
        policy = Self {
            budget,
            stages,
            defaults,
            rules: rule,
            roles,
            ..policy
        };
        policy.check(text)?;
        let section = text.find("[budget").unwrap_or_default();
        let line = |model: &String| {
            let at = text[section..]
                .find(model.as_str())
                .map_or(section, |at| section + at);
            (model.clone(), policy.line(&(at..at)))
        };
        policy.model_budgets = policy.budget.per_model.keys().map(line).collect();
        Ok(policy)
    }

    pub(crate) fn line(&self, span: &Range<usize>) -> usize {
        self.lines.partition_point(|start| *start <= span.start)
    }

    pub(crate) fn has_stage(&self, stage: &str) -> bool {
        STAGES.contains(&stage) || self.stages.iter().any(|own| own == stage)
    }

    fn error(&self, span: Range<usize>, message: String) -> PolicyError {
        PolicyError {
            line: self.line(&span),
            message,
        }
    }

    fn check(&self, text: &str) -> Result<(), PolicyError> {
        let used = self
            .rules
            .iter()
            .flat_map(|rule| rule.stage.iter().flatten());
        for stage in used.chain(&self.defaults.stage_fallback) {
            if !self.has_stage(stage.get_ref()) {
                let message = format!(
                    "unknown stage {:?}: use one of {}, or add it to `stages`",
                    stage.get_ref(),
                    STAGES.join(", ")
                );
                return Err(self.error(stage.span(), message));
            }
        }
        let mut names = BTreeSet::new();
        for rule in &self.rules {
            if !names.insert(rule.name.get_ref()) {
                let message = format!("rule {:?} is defined twice", rule.name.get_ref());
                return Err(self.error(rule.name.span(), message));
            }
            if let Some(limit) = rule
                .max_cost_per_mtok_out
                .as_ref()
                .filter(|p| !valid(*p.get_ref()))
            {
                return Err(self.error(limit.span(), "the price must be zero or more".into()));
            }
        }
        // Budgets: a limit that can never apply would give false comfort.
        let budget = text.find("[budget").map_or(0..0, |at| at..at);
        for key in self.budget.per_stage.keys() {
            if !key
                .strip_suffix("_usd")
                .is_some_and(|stage| self.has_stage(stage))
            {
                let message = format!("unknown budget {key:?}: expected a stage and _usd");
                return Err(self.error(budget, message));
            }
        }
        let per_model = self.budget.per_model.values().map(|model| &model.usd);
        let mut limits = self
            .budget
            .per_stage
            .values()
            .chain(per_model)
            .chain(&self.budget.campaign_usd);
        if limits.any(|usd| !valid(*usd)) {
            return Err(self.error(budget, "budgets must be zero or more".into()));
        }
        Ok(())
    }
}

fn valid(usd: f64) -> bool {
    usd.is_finite() && usd >= 0.0
}
