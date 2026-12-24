//! Asking the user before a job costs much money or time (FR-7.5).

use crate::JobSpec;
use harness_sandbox::AuditLog;
use harness_store::{Database, Id, StoreError, StoredQuestion};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fmt, sync::Arc, time::Duration};

/// What one launch costs, whether it is finished or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Price {
    /// Nothing.
    Free,
    /// No more than this, with everything that is charged for besides the program's own time.
    AtMost {
        /// Millionths of a US dollar.
        micro_usd: u64,
    },
    /// Nobody can say. The user is always asked.
    Unknown,
}

impl Price {
    fn micro_usd(self) -> Option<u64> {
        match self {
            Self::Free => Some(0),
            Self::AtMost { micro_usd } => Some(micro_usd),
            Self::Unknown => None,
        }
    }
}

/// A job that can take or cost more than this needs the user's approval.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AskAbove {
    /// Millionths of a US dollar.
    pub micro_usd: u64,
    /// The time limits of all chunks together.
    pub time: Duration,
}

/// Asks before anything costs money, and before anything that can take more than an hour.
impl Default for AskAbove {
    fn default() -> Self {
        Self {
            micro_usd: 0,
            time: Duration::from_secs(60 * 60),
        }
    }
}

/// The most that a job can take and cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Expense {
    /// The time limits of all chunks together.
    pub time: Duration,
    /// Millionths of a US dollar, with what is spent already. `None` if nobody knows.
    pub micro_usd: Option<u64>,
    /// The most that earlier launches of the job have cost. `None` if nobody knows.
    pub spent_micro_usd: Option<u64>,
    /// How often its program is started in all, if nothing interrupts it any more. If nobody knows
    /// the cost, a yes covers this many starts.
    pub launches: u32,
}

impl fmt::Display for Expense {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let minutes = self.time.as_millis().div_ceil(60_000);
        let (number, unit) = match minutes {
            120.. if minutes.is_multiple_of(60) => (minutes / 60, "hours"),
            1 => (1, "minute"),
            _ => (minutes, "minutes"),
        };
        write!(f, "it can compute for {number} {unit}")?;
        // Never less than it is.
        let usd = |micro_usd: u64| {
            let cents = micro_usd.div_ceil(10_000);
            format!("{}.{:02} USD", cents / 100, cents % 100)
        };
        match self.micro_usd {
            Some(0) => write!(f, " and costs nothing")?,
            Some(cost) => write!(f, " and cost up to {}", usd(cost))?,
            None => {
                let starts = if self.launches == 1 {
                    "start"
                } else {
                    "starts"
                };
                let launches = self.launches;
                write!(
                    f,
                    ", and nobody knows what it costs (up to {launches} {starts})"
                )?;
            }
        }
        if let Some(spent @ 1..) = self.spent_micro_usd {
            write!(f, ", of which up to {} are spent", usd(spent))?;
        }
        Ok(())
    }
}

/// How far a job is, as far as its price matters.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Spent {
    /// How often its program was started.
    pub launches: u32,
    /// Finished chunks.
    pub chunks: u32,
    /// The most that its launches have cost. `None` if nobody knows.
    pub micro_usd: Option<u64>,
}

impl Spent {
    /// What the job can take and cost in all, if nothing interrupts it any more.
    pub fn expense(self, spec: &JobSpec, price: Price) -> Expense {
        let chunks = spec.chunks.unwrap_or(1);
        let left = chunks.saturating_sub(self.chunks);
        let rest = price
            .micro_usd()
            .map(|price| price.saturating_mul(left.into()));
        Expense {
            time: spec.needs.time.saturating_mul(chunks),
            micro_usd: self.and(rest),
            spent_micro_usd: self.micro_usd,
            launches: self.launches.saturating_add(left),
        }
    }

    fn and(self, more: Option<u64>) -> Option<u64> {
        Some(self.micro_usd?.saturating_add(more?))
    }

    /// Whether the next launch needs an answer that is not there. `granted` is what the user has
    /// said yes to.
    pub fn must_ask(
        self,
        spec: &JobSpec,
        price: Price,
        limit: AskAbove,
        granted: Option<Expense>,
    ) -> bool {
        // Interruptions are normal and do not count, so this is asked once.
        let time = spec.needs.time.saturating_mul(spec.chunks.unwrap_or(1));
        let most = granted.map_or(limit.time, |granted| granted.time);
        if time > most {
            return true;
        }
        // At first the whole job counts, later only what comes next: it can have been interrupted.
        let cost = match (self.launches, price.micro_usd()) {
            (_, Some(0)) => return false,
            (0, _) => self.expense(spec, price).micro_usd,
            (_, price) => self.and(price),
        };
        let Some(granted) = granted else {
            return cost.is_none_or(|cost| cost > limit.micro_usd);
        };
        match (cost, granted.micro_usd) {
            (Some(cost), Some(most)) => cost > most,
            (None, Some(_)) => true,
            // There is no amount to compare with, so a yes covers a number of starts.
            (_, None) => self.launches >= granted.launches,
        }
    }
}

/// Something that the user has to decide about a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// Identifies it.
    pub id: Id,
    /// The job. It waits for the answer.
    pub job: Id,
    /// Where it would run.
    pub backend: String,
    /// What it can take and cost. A yes covers this and no more.
    pub expense: Expense,
}

/// What the database keeps of a question.
#[derive(Serialize, Deserialize)]
pub(crate) struct Asked {
    pub backend: String,
    pub expense: Expense,
}

impl Question {
    pub(crate) fn read(stored: StoredQuestion) -> Result<Self, StoreError> {
        let Asked { backend, expense } = serde_json::from_value(stored.request)?;
        Ok(Self {
            id: stored.id,
            job: stored.job,
            backend,
            expense,
        })
    }
}

/// Why a decision does not count.
#[derive(Debug, thiserror::Error)]
pub enum DecideError {
    /// It could not be written to the audit log.
    #[error("nothing was decided, because the audit log cannot be written: {0}")]
    Unaudited(String),
    /// The question is not open any more, or the database failed.
    #[error("nothing was decided: {0}")]
    Store(#[from] StoreError),
}

/// The right to decide for the user. It belongs to the interface that the user sees. Agents and
/// their tools must never get one, so [`Jobs`](crate::Jobs) has no way to it.
pub struct Approver {
    database: Arc<Database>,
    audit: Arc<dyn AuditLog>,
}

impl Approver {
    /// Decides about the jobs in this database.
    #[must_use]
    pub fn new(database: Arc<Database>, audit: Arc<dyn AuditLog>) -> Self {
        Self { database, audit }
    }

    /// Everything that waits for the user, oldest first.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it cannot be read.
    pub fn pending(&self) -> Result<Vec<Question>, StoreError> {
        let questions = self.database.open_questions()?;
        questions.into_iter().map(Question::read).collect()
    }

    /// Writes down what the user has decided. Only the first decision counts.
    ///
    /// # Errors
    /// Returns [`DecideError`] if it does not count. The job then waits on, if it still can.
    pub fn decide(&self, question: Id, granted: bool) -> Result<(), DecideError> {
        let open = self.pending()?;
        let open = open.into_iter().find(|one| one.id == question);
        let open = open.ok_or(StoreError::NoSuchQuestion(question))?;
        let write = |action: &str| {
            let detail = json!({
                "question": question.to_string(),
                "job": open.job.to_string(),
                "micro_usd": open.expense.micro_usd,
                "seconds": open.expense.time.as_secs(),
                "launches": open.expense.launches,
            });
            let written = self.audit.write("user", action, &detail);
            written.map_err(DecideError::Unaudited)
        };
        write(match granted {
            true => "approval_granted",
            false => "approval_refused",
        })?;
        if let Err(error) = self.database.answer_question(question, granted) {
            // Someone else was faster. The entry above must not stand alone.
            write("approval_not_counted")?;
            return Err(error.into());
        }
        Ok(())
    }
}
