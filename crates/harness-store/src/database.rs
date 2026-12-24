use crate::{StoreError, audit::Signer, error::io_error, session::create_folder};
use harness_types::Id;
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Each version adds one script. Released scripts never change.
const VERSIONS: [&str; 5] = [
    include_str!("schema.sql"),
    include_str!("trace_index.sql"),
    include_str!("audit_signature.sql"),
    include_str!("job_cancel.sql"),
    include_str!("question.sql"),
];

/// Live state that several processes of the user share: jobs, the audit log and the candidate
/// ledger. Only the harness opens it; tools in sandboxes ask the harness.
#[derive(Debug)]
pub struct Database {
    connection: Mutex<Connection>,
    pub(crate) signer: Signer,
}

/// One line of the audit log.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditEntry {
    /// When, in milliseconds since 1970.
    pub at_ms: i64,
    /// Who.
    pub actor: String,
    /// Did what.
    pub action: String,
    /// The particulars.
    pub detail: Value,
}

/// A long-running job that this process has claimed.
#[derive(Clone, Debug)]
pub struct Job {
    /// Which job.
    pub id: Id,
    /// What it works on.
    pub input: Value,
    /// Where an earlier holder got to.
    pub checkpoint: Option<Value>,
    /// How often it has been claimed. More than 1 means that an earlier holder did not finish.
    pub attempt: i64,
    /// Proves the claim.
    pub lease: JobLease,
}

/// What is known about a job, whoever holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct JobView {
    /// What it works on.
    pub input: Value,
    /// Where its last holder got to.
    pub checkpoint: Option<Value>,
    /// How it ended, if it has.
    pub result: Option<Value>,
    /// How often it was claimed.
    pub attempt: i64,
    /// Whether someone is working on it.
    pub is_held: bool,
    /// Whether it was asked to stop.
    pub is_cancelled: bool,
}

/// The right to work on a job, until it runs out.
#[derive(Clone, Debug)]
pub struct JobLease(pub(crate) Lease);

#[derive(Clone, Debug)]
pub struct Lease {
    pub row: i64,
    pub attempt: i64,
}

impl Database {
    /// Opens or creates the database.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the file cannot be used, is from a newer version, or is on a
    /// file system that cannot hold it safely.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(folder) = path.parent() {
            create_folder(folder).map_err(|error| io_error(folder, error))?;
        }
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(10))?;
        let mode = write_ahead(&connection)?;
        if mode != "wal" {
            return Err(StoreError::UnsafeLocation { path: path.into() });
        }
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let setup = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = setup.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let done = usize::try_from(version)
            .ok()
            .and_then(|version| VERSIONS.get(version..));
        let Some(missing) = done else {
            let found = version.to_string();
            return Err(StoreError::NewerVersion {
                path: path.into(),
                found,
            });
        };
        for script in missing {
            setup.execute_batch(script)?;
        }
        if !missing.is_empty() {
            setup.pragma_update(None, "user_version", VERSIONS.len())?;
        }
        let signer = Signer::open(path, &setup)?;
        setup.commit()?;
        Ok(Self {
            connection: Mutex::new(connection),
            signer,
        })
    }

    /// Looks for damage.
    ///
    /// # Errors
    /// Returns [`StoreError::Table`] if there is any.
    pub fn check(&self) -> Result<(), StoreError> {
        let connection = self.lock();
        let found: String =
            connection.pragma_query_value(None, "integrity_check", |row| row.get(0))?;
        if found == "ok" {
            Ok(())
        } else {
            Err(StoreError::Table(found))
        }
    }

    /// The audit log, oldest first.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it cannot be read.
    pub fn audit_log(&self) -> Result<Vec<AuditEntry>, StoreError> {
        let connection = self.lock();
        let mut entries =
            connection.prepare("SELECT at_ms, actor, action, detail FROM audit ORDER BY id")?;
        let entries = entries.query_map([], |row| {
            let (at_ms, actor, action) = (row.get(0)?, row.get(1)?, row.get(2)?);
            Ok(AuditEntry {
                at_ms,
                actor,
                action,
                detail: json(row, 3)?,
            })
        })?;
        Ok(entries.collect::<Result<_, _>>()?)
    }

    /// Queues a job for whoever claims jobs of this kind.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn add_job(&self, kind: &str, input: &Value) -> Result<Id, StoreError> {
        let id = Id::generate();
        self.lock().execute(
            "INSERT INTO job (id, kind, input) VALUES (?, ?, ?)",
            params![id.to_string(), kind, input.to_string()],
        )?;
        Ok(id)
    }

    /// Claims the oldest unfinished job of a kind that nobody holds: one that is new, or whose
    /// holder died or stalled. Jobs that wait for an answer are left out. Call this on startup to resume what was interrupted. The claim
    /// lasts for `time` unless it is renewed.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn claim_job(&self, kind: &str, time: Duration) -> Result<Option<Job>, StoreError> {
        let job = self.lock().query_row(
            "UPDATE job SET attempt = attempt + 1, held_until_ms = ?1 WHERE row = (
                 SELECT row FROM job WHERE kind = ?2 AND result IS NULL AND held_until_ms <= ?3
                 AND (cancelled = 1 OR NOT EXISTS (
                     SELECT 1 FROM question
                     WHERE job = job.row AND granted IS NULL AND until_ms > ?3
                 ))
                 ORDER BY row LIMIT 1
             ) RETURNING row, attempt, id, input, checkpoint",
            params![until(time), kind, now()],
            |row| {
                let lease = Lease {
                    row: row.get(0)?,
                    attempt: row.get(1)?,
                };
                let checkpoint = row.get::<_, Option<String>>(4)?;
                Ok(Job {
                    attempt: lease.attempt,
                    lease: JobLease(lease),
                    id: row
                        .get::<_, String>(2)?
                        .parse()
                        .map_err(|error| unreadable(2, error))?,
                    input: json(row, 3)?,
                    checkpoint: checkpoint.map(|_| json(row, 4)).transpose()?,
                })
            },
        );
        Ok(job.optional()?)
    }

    /// Notes how far a job has got, for whoever resumes it.
    ///
    /// # Errors
    /// Returns [`StoreError::LeaseLost`] if someone else has the job now. Stop working then.
    pub fn checkpoint_job(&self, lease: &JobLease, state: &Value) -> Result<(), StoreError> {
        self.change_job(lease, "checkpoint = ?3", &state.to_string())
    }

    /// Holds a job for `time` from now.
    ///
    /// # Errors
    /// As [`Self::checkpoint_job`].
    pub fn renew_job(&self, lease: &JobLease, time: Duration) -> Result<(), StoreError> {
        self.change_job(lease, "held_until_ms = ?3", &until(time))
    }

    /// Finishes a job, whether it worked or not.
    ///
    /// # Errors
    /// As [`Self::checkpoint_job`].
    pub fn finish_job(&self, lease: &JobLease, result: &Value) -> Result<(), StoreError> {
        self.change_job(lease, "result = ?3", &result.to_string())
    }

    /// What a finished job returned.
    ///
    /// # Errors
    /// Returns [`StoreError`] if there is no such job.
    pub fn job_result(&self, id: Id) -> Result<Option<Value>, StoreError> {
        let connection = self.lock();
        let query = "SELECT result FROM job WHERE id = ?";
        Ok(connection.query_row(query, [id.to_string()], |row| {
            let result = row.get::<_, Option<String>>(0)?;
            result.map(|_| json(row, 0)).transpose()
        })?)
    }

    /// Looks a job up without claiming it.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn job(&self, id: Id) -> Result<Option<JobView>, StoreError> {
        let query = "SELECT input, checkpoint, result, attempt,
                            held_until_ms > ?2 AND result IS NULL, cancelled
                     FROM job WHERE id = ?1";
        let maybe = |row: &Row<'_>, column| {
            let text = row.get::<_, Option<String>>(column)?;
            text.map(|_| json(row, column)).transpose()
        };
        let connection = self.lock();
        let job = connection.query_row(query, params![id.to_string(), now()], |row| {
            Ok(JobView {
                input: json(row, 0)?,
                checkpoint: maybe(row, 1)?,
                result: maybe(row, 2)?,
                attempt: row.get(3)?,
                is_held: row.get(4)?,
                is_cancelled: row.get(5)?,
            })
        });
        Ok(job.optional()?)
    }

    /// Asks for a job to be stopped. It is still handed out to whoever claims it, because only its
    /// holder can stop what may be running and write the result. After its end this does nothing.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn cancel_job(&self, id: Id) -> Result<(), StoreError> {
        let change = "UPDATE job SET cancelled = 1 WHERE id = ? AND result IS NULL";
        self.lock().execute(change, [id.to_string()])?;
        Ok(())
    }

    fn change_job(
        &self,
        JobLease(lease): &JobLease,
        change: &str,
        value: &dyn rusqlite::ToSql,
    ) -> Result<(), StoreError> {
        held(self.lock().execute(
            &format!("UPDATE job SET {change} WHERE row = ?1 AND attempt = ?2 AND result IS NULL"),
            params![lease.row, lease.attempt, value],
        )?)
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Checks that a change by a lease's holder went through.
pub fn held(changed: usize) -> Result<(), StoreError> {
    if changed == 1 {
        Ok(())
    } else {
        Err(StoreError::LeaseLost)
    }
}

/// Switching a new file over fails at once, without waiting, if another process is doing it.
fn write_ahead(connection: &Connection) -> rusqlite::Result<String> {
    let mut tries = 0;
    loop {
        let mode =
            connection.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0));
        match mode {
            Err(error)
                if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && tries < 100 =>
            {
                tries += 1;
                thread::sleep(Duration::from_millis(20));
            }
            mode => return mode,
        }
    }
}

pub fn now() -> i64 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(since.as_millis()).unwrap_or(i64::MAX)
}

pub fn until(time: Duration) -> i64 {
    now().saturating_add(i64::try_from(time.as_millis()).unwrap_or(i64::MAX))
}

pub fn json(row: &Row<'_>, column: usize) -> rusqlite::Result<Value> {
    let text = row.get::<_, String>(column)?;
    serde_json::from_str(&text).map_err(|error| unreadable(column, error))
}

pub fn unreadable(
    column: usize,
    error: impl std::error::Error + Send + Sync + 'static,
) -> rusqlite::Error {
    let kind = rusqlite::types::Type::Text;
    rusqlite::Error::FromSqlConversionFailure(column, kind, Box::new(error))
}
