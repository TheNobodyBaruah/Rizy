use crate::{Database, StoreError};
use harness_types::{DataClass, Id};
use rusqlite::{TransactionBehavior, params};
use std::collections::HashMap;

/// Where one step is and what it can be found by (FR-5.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRow {
    /// The step.
    pub step: Id,
    /// Its session.
    pub session: Id,
    /// Its campaign.
    pub campaign: Option<String>,
    /// The model that was asked.
    pub model: Option<String>,
    /// The kind of work.
    pub stage: Option<String>,
    /// How sensitive it is.
    pub data_class: DataClass,
    /// When it began, in milliseconds since 1970.
    pub at_ms: i64,
    /// Where its line begins in the file, in bytes.
    pub offset: u64,
}

/// A grader's verdict on a step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerdictRow {
    /// The step.
    pub step: Id,
    /// The oracle, if one gave the verdict.
    pub oracle: Option<String>,
    /// Whether the step passed, if the verdict says so.
    pub passed: Option<bool>,
    /// Where its line begins in the file, in bytes.
    pub offset: u64,
    /// Its place among the verdicts in that line.
    pub position: u32,
}

/// Which steps to find. Every field that is set must match.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StepFilter {
    /// Only this session.
    pub session: Option<Id>,
    /// Only this campaign.
    pub campaign: Option<String>,
    /// Only this model.
    pub model: Option<String>,
    /// Only this stage.
    pub stage: Option<String>,
    /// Only steps from this time on, in milliseconds since 1970.
    pub since_ms: Option<i64>,
    /// Only steps that are at most this sensitive.
    pub at_most: Option<DataClass>,
    /// Only steps that failed an oracle.
    pub failed_oracle: bool,
}

/// The index of recorded steps. It holds nothing that is not in the trace files.
impl Database {
    /// The files that are indexed and how much of each.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn indexed_files(&self) -> Result<HashMap<String, u64>, StoreError> {
        let connection = self.lock();
        let mut files = connection.prepare("SELECT name, bytes FROM trace_file")?;
        let files = files.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(files.collect::<Result<_, _>>()?)
    }

    /// Adds what a file holds up to `bytes`. Adding something twice changes nothing.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn index_file(
        &self,
        name: &str,
        bytes: u64,
        steps: &[StepRow],
        verdicts: &[VerdictRow],
    ) -> Result<(), StoreError> {
        let mut connection = self.lock();
        let all = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        all.execute(
            "INSERT INTO trace_file (name, bytes) VALUES (?1, ?2)
             ON CONFLICT DO UPDATE SET bytes = max(bytes, ?2)",
            params![name, bytes],
        )?;
        for row in steps {
            all.execute(
                "INSERT OR REPLACE INTO trace_step
                 (step, file, offset, session, campaign, model, stage, data_class, at_ms)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    row.step.to_string(),
                    name,
                    row.offset,
                    row.session.to_string(),
                    row.campaign,
                    row.model,
                    row.stage,
                    row.data_class as i64,
                    row.at_ms
                ],
            )?;
        }
        for row in verdicts {
            all.execute(
                "INSERT OR REPLACE INTO trace_verdict (step, file, offset, position, oracle, passed)
                 VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    row.step.to_string(),
                    name,
                    row.offset, row.position, row.oracle,
                    row.passed
                ],
            )?;
        }
        Ok(all.commit()?)
    }

    /// Forgets a file that is gone.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn unindex_file(&self, name: &str) -> Result<(), StoreError> {
        self.lock()
            .execute("DELETE FROM trace_file WHERE name = ?", [name])?;
        Ok(())
    }

    /// Finds steps, session by session and oldest first, as the name of the file and the position in it.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn find_steps(&self, filter: &StepFilter) -> Result<Vec<(String, u64)>, StoreError> {
        let connection = self.lock();
        let mut query = connection.prepare(
            "SELECT file, offset FROM trace_step AS s
             WHERE (?1 IS NULL OR session = ?1) AND (?2 IS NULL OR campaign = ?2)
               AND (?3 IS NULL OR model = ?3) AND (?4 IS NULL OR stage = ?4)
               AND (?5 IS NULL OR at_ms >= ?5)
               AND (?7 IS NULL OR data_class <= ?7)
               AND (NOT ?6 OR EXISTS (SELECT 1 FROM trace_verdict AS v
                    WHERE v.step = s.step AND v.oracle IS NOT NULL AND v.passed = 0))
             ORDER BY session, step",
        )?;
        let found = query.query_map(
            params![
                filter.session.map(|id| id.to_string()),
                filter.campaign,
                filter.model,
                filter.stage,
                filter.since_ms,
                filter.failed_oracle,
                filter.at_most.map(|class| class as i64)
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(found.collect::<Result<_, _>>()?)
    }
}
