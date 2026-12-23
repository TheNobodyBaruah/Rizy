use harness_ai::{ModelDescriptor, ModelId, Usage};
use harness_route::{Budget, Router};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

/// Rounding in sums of prices must not trip a limit.
const TOLERANCE: f64 = 1e-9;

/// US dollars spent.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Spend {
    /// In all.
    pub total_usd: f64,
    /// By model.
    pub by_model: BTreeMap<String, f64>,
    /// By stage.
    pub by_stage: BTreeMap<String, f64>,
}

/// Which limit was reached.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetLimit {
    /// The whole campaign's.
    Campaign,
    /// One stage's.
    Stage(String),
    /// One model's.
    Model(ModelId),
}

/// Counts spending against the policy's budgets (FR-3.9). Each budget has an account of its own,
/// so that one policy file cannot change what another one's limit covers.
#[derive(Debug)]
pub struct Ledger {
    /// Each budget and the position of its account.
    budgets: Vec<(Budget, usize)>,
    /// Shared by a whole tree of agents, so that checking several accounts is one step.
    accounts: Arc<Mutex<Vec<Account>>>,
}

#[derive(Debug, Default)]
struct Account {
    spent: Spend,
    /// Set aside for requests that are under way.
    reserved: Spend,
}

impl Ledger {
    /// An empty ledger with the limits of the router's policy files.
    #[must_use]
    pub fn for_policy(router: &Router) -> Arc<Self> {
        let budgets: Vec<_> = router.budgets().into_iter().cloned().zip(0..).collect();
        let accounts = budgets.iter().map(|_| Account::default()).collect();
        Arc::new(Self {
            budgets,
            accounts: Arc::new(Mutex::new(accounts)),
        })
    }

    /// The ledger for a subagent. It spends from the same budgets, except those with
    /// `include_subagents` off, of which it gets a fresh copy.
    #[must_use]
    pub fn for_child(self: &Arc<Self>) -> Arc<Self> {
        let mut accounts = self.lock();
        let mut budgets = self.budgets.clone();
        for (budget, account) in &mut budgets {
            if !budget.include_subagents {
                *account = accounts.len();
                accounts.push(Account::default());
            }
        }
        Arc::new(Self {
            budgets,
            accounts: Arc::clone(&self.accounts),
        })
    }

    /// What has been spent so far, by this agent and all that share one of its budgets.
    #[must_use]
    pub fn spend(&self) -> Spend {
        let accounts = self.lock();
        let own = self
            .budgets
            .iter()
            .map(|(_, account)| &accounts[*account].spent);
        own.max_by(|a, b| a.total_usd.total_cmp(&b.total_usd))
            .cloned()
            .unwrap_or_default()
    }

    /// Sets aside what a request may cost at most.
    ///
    /// # Errors
    /// Returns the limit it could exceed, counting other requests under way.
    pub fn reserve(
        self: &Arc<Self>,
        model: &ModelId,
        stage: &str,
        usd: f64,
    ) -> Result<Reservation, BudgetLimit> {
        let mut accounts = self.lock();
        for (budget, account) in &self.budgets {
            let account = &accounts[*account];
            let exceeds = |limit: Option<f64>, used: f64| {
                limit.is_some_and(|limit| used + usd > limit + TOLERANCE)
            };
            if exceeds(
                budget.campaign_usd,
                account.spent.total_usd + account.reserved.total_usd,
            ) {
                return Err(BudgetLimit::Campaign);
            }
            let used = account.used(|spend| &spend.by_stage, stage);
            if exceeds(budget.per_stage.get(&format!("{stage}_usd")).copied(), used) {
                return Err(BudgetLimit::Stage(stage.into()));
            }
            if exceeds(model_limit(budget, model), account.used_by(model)) {
                return Err(BudgetLimit::Model(model.clone()));
            }
        }
        for (_, account) in &self.budgets {
            accounts[*account].reserved.add(model, stage, usd);
        }
        drop(accounts);
        Ok(Reservation {
            ledger: Arc::clone(self),
            model: model.clone(),
            stage: stage.into(),
            usd,
            under_way: false,
        })
    }

    /// Whether `usd` more would exceed the model's own limit.
    pub(crate) fn is_spent(&self, model: &ModelId, usd: f64) -> bool {
        let accounts = self.lock();
        self.budgets.iter().any(|(budget, account)| {
            let used = accounts[*account].used_by(model) + usd;
            model_limit(budget, model).is_some_and(|limit| used > limit + TOLERANCE)
        })
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Account>> {
        self.accounts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn model_limit(budget: &Budget, model: &ModelId) -> Option<f64> {
    budget
        .per_model
        .get(&model.to_string())
        .map(|limit| limit.usd)
}

impl Account {
    fn used(&self, part: fn(&Spend) -> &BTreeMap<String, f64>, key: &str) -> f64 {
        [&self.spent, &self.reserved]
            .iter()
            .filter_map(|spend| part(spend).get(key))
            .sum()
    }

    fn used_by(&self, model: &ModelId) -> f64 {
        self.used(|spend| &spend.by_model, &model.to_string())
    }
}

impl Spend {
    fn add(&mut self, model: &ModelId, stage: &str, usd: f64) {
        self.total_usd += usd;
        *self.by_model.entry(model.to_string()).or_default() += usd;
        *self.by_stage.entry(stage.into()).or_default() += usd;
    }
}

/// Money set aside for one request. Dropping it returns the money, unless the request is under
/// way: what that will cost is unknown, so it is charged in full.
#[derive(Debug)]
pub struct Reservation {
    ledger: Arc<Ledger>,
    model: ModelId,
    stage: String,
    usd: f64,
    under_way: bool,
}

impl Reservation {
    /// Records what the request really cost.
    pub fn settle(mut self, usd: f64) {
        self.under_way = false;
        self.charge(usd);
    }

    fn charge(&self, usd: f64) {
        let mut accounts = self.ledger.lock();
        for (_, account) in &self.ledger.budgets {
            accounts[*account].spent.add(&self.model, &self.stage, usd);
        }
    }

    /// Records the full amount, for a request whose real cost is unknown.
    pub fn settle_in_full(self) {
        let usd = self.usd;
        self.settle(usd);
    }

    /// Says whether the provider may be working on the request.
    pub(crate) fn under_way(&mut self, under_way: bool) {
        self.under_way = under_way;
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.under_way {
            self.charge(self.usd);
        }
        let mut accounts = self.ledger.lock();
        for (_, account) in &self.ledger.budgets {
            accounts[*account]
                .reserved
                .add(&self.model, &self.stage, -self.usd);
        }
    }
}

/// What `usage` costs. Descriptors have no cache prices, so this overstates cached input: reads
/// count as ordinary input, and writes as a quarter more.
#[allow(
    clippy::cast_precision_loss,
    reason = "token counts are far below 2^52"
)]
pub fn cost(model: &ModelDescriptor, usage: &Usage) -> f64 {
    let input = (usage.input + usage.cache_read) as f64 + usage.cache_write as f64 * 1.25;
    (input * model.usd_per_mtok_in + usage.output as f64 * model.usd_per_mtok_out) / 1e6
}
