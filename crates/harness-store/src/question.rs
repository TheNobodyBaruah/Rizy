//! Questions to the user about jobs. A job waits until its question is answered.

use crate::{
    Database, Id, JobLease, StoreError,
    database::{held, json, now, unreadable},
};
use rusqlite::{Row, Transaction, TransactionBehavior, params};
use serde_json::Value;

/// Something that the user has to decide.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredQuestion {
    /// Identifies it.
    pub id: Id,
    /// The job that waits for it.
    pub job: Id,
    /// What was asked.
    pub request: Value,
    /// The answer, once there is one.
    pub granted: Option<bool>,
}

const FIELDS: &str = "SELECT question.id, job.id, request, granted
                      FROM question JOIN job ON job.row = question.job";

/// Only these can be answered.
const IS_OPEN: &str = "granted IS NULL AND result IS NULL AND cancelled = 0 AND until_ms > ?1";

impl Database {
    /// Queues a job that waits for an answer. Nobody gets it before that, not even for a moment.
    /// Without an answer it is handed out at the time `until_ms`, in milliseconds since 1970, so
    /// that someone can end it. Returns the job and the question.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn add_held_job(
        &self,
        kind: &str,
        input: &Value,
        request: &Value,
        until_ms: u64,
    ) -> Result<(Id, Id), StoreError> {
        let mut connection = self.lock();
        let change = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = Id::generate();
        change.execute(
            "INSERT INTO job (id, kind, input) VALUES (?, ?, ?)",
            params![job.to_string(), kind, input.to_string()],
        )?;
        let question = ask(&change, change.last_insert_rowid(), request, until_ms)?;
        change.commit()?;
        Ok((job, question))
    }

    /// Gives a job back until a question is answered, as with [`Self::add_held_job`].
    ///
    /// # Errors
    /// Returns [`StoreError::LeaseLost`] if someone else has the job now.
    pub fn hold_job(
        &self,
        JobLease(lease): &JobLease,
        request: &Value,
        until_ms: u64,
    ) -> Result<Id, StoreError> {
        let mut connection = self.lock();
        let change = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        held(change.execute(
            "UPDATE job SET held_until_ms = 0
             WHERE row = ?1 AND attempt = ?2 AND result IS NULL",
            params![lease.row, lease.attempt],
        )?)?;
        let question = ask(&change, lease.row, request, until_ms)?;
        change.commit()?;
        Ok(question)
    }

    /// Everything that still needs an answer, oldest first.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn open_questions(&self) -> Result<Vec<StoredQuestion>, StoreError> {
        let connection = self.lock();
        let query = format!("{FIELDS} WHERE {IS_OPEN} ORDER BY question.row");
        let mut questions = connection.prepare(&query)?;
        let questions = questions.query_map([now()], read)?;
        Ok(questions.collect::<Result<_, _>>()?)
    }

    /// All questions about a job, oldest first.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn questions_of(&self, job: Id) -> Result<Vec<StoredQuestion>, StoreError> {
        let connection = self.lock();
        let query = format!("{FIELDS} WHERE job.id = ? ORDER BY question.row");
        let mut questions = connection.prepare(&query)?;
        let questions = questions.query_map([job.to_string()], read)?;
        Ok(questions.collect::<Result<_, _>>()?)
    }

    /// Answers a question. Only the first answer counts.
    ///
    /// # Errors
    /// Returns [`StoreError::NoSuchQuestion`] if it is not open, or not any more.
    pub fn answer_question(&self, id: Id, granted: bool) -> Result<(), StoreError> {
        let changed = self.lock().execute(
            &format!(
                "UPDATE question SET granted = ?2, answered_ms = ?1 WHERE row IN (
                     SELECT question.row FROM question JOIN job ON job.row = question.job
                     WHERE question.id = ?3 AND {IS_OPEN}
                 )"
            ),
            params![now(), granted, id.to_string()],
        )?;
        held(changed).map_err(|_| StoreError::NoSuchQuestion(id))
    }
}

fn ask(
    change: &Transaction<'_>,
    job: i64,
    request: &Value,
    until_ms: u64,
) -> Result<Id, StoreError> {
    let id = Id::generate();
    let until_ms = i64::try_from(until_ms).unwrap_or(i64::MAX);
    change.execute(
        "INSERT INTO question (id, job, request, until_ms) VALUES (?, ?, ?, ?)",
        params![id.to_string(), job, request.to_string(), until_ms],
    )?;
    Ok(id)
}

fn read(row: &Row<'_>) -> rusqlite::Result<StoredQuestion> {
    let id = |column| {
        let id = row.get::<_, String>(column)?.parse();
        id.map_err(|error| unreadable(column, error))
    };
    Ok(StoredQuestion {
        id: id(0)?,
        job: id(1)?,
        request: json(row, 2)?,
        granted: row.get(3)?,
    })
}
