use crate::{
    Database, StoreError,
    database::{Lease, held, now, until},
};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::{fmt, str::FromStr, time::Duration};

/// The canonical identifier of a chemical structure: a standard `InChIKey`. Other notations can
/// write one structure in many ways, which would let a rejected one back in.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StructureKey(String);

impl FromStr for StructureKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let parts: Vec<_> = text.split('-').map(str::len).collect();
        let letters = text
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_uppercase());
        if letters && parts == [14, 10, 1] && text.as_bytes()[23] == b'S' {
            Ok(Self(text.into()))
        } else {
            Err(format!("{text:?} is not a standard InChIKey"))
        }
    }
}

impl fmt::Display for StructureKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a campaign knows about a structure.
#[derive(Clone, Debug)]
pub enum Candidate {
    /// Nothing yet. The caller has claimed it and may evaluate it now.
    New(CandidateLease),
    /// Someone is evaluating it at the moment.
    InProgress,
    /// It was rejected. Do not evaluate it again.
    Rejected {
        /// Why.
        reason: String,
        /// When, in milliseconds since 1970.
        at_ms: i64,
    },
    /// It passed.
    Accepted {
        /// Why.
        reason: String,
        /// When, in milliseconds since 1970.
        at_ms: i64,
    },
}

/// The right to evaluate a structure, until it runs out.
#[derive(Clone, Debug)]
pub struct CandidateLease(Lease);

/// The candidate ledger (FR-4.7).
impl Database {
    /// Looks a structure up and claims it if it is new, in one step. Call this before computing
    /// anything. The claim lasts for `time`; if its holder dies, the next caller gets it.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the database fails.
    pub fn claim_candidate(
        &self,
        campaign: &str,
        structure: &StructureKey,
        time: Duration,
    ) -> Result<Candidate, StoreError> {
        let mut connection = self.lock();
        let step = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known = step.query_row(
            "SELECT accepted, reason, decided_ms, held_until_ms FROM candidate
             WHERE campaign = ? AND structure = ?",
            params![campaign, structure.0],
            |row| {
                Ok(match row.get(0)? {
                    Some(true) => Some(Candidate::Accepted {
                        reason: row.get(1)?,
                        at_ms: row.get(2)?,
                    }),
                    Some(false) => Some(Candidate::Rejected {
                        reason: row.get(1)?,
                        at_ms: row.get(2)?,
                    }),
                    None if row.get::<_, i64>(3)? > now() => Some(Candidate::InProgress),
                    None => None,
                })
            },
        );
        if let Some(known) = known.optional()?.flatten() {
            return Ok(known);
        }
        let lease = step.query_row(
            "INSERT INTO candidate (campaign, structure, attempt, held_until_ms)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT DO UPDATE SET attempt = attempt + 1, held_until_ms = ?3
             RETURNING row, attempt",
            params![campaign, structure.0, until(time)],
            |row| {
                Ok(Lease {
                    row: row.get(0)?,
                    attempt: row.get(1)?,
                })
            },
        )?;
        step.commit()?;
        Ok(Candidate::New(CandidateLease(lease)))
    }

    /// Records that a structure failed, and why. Every later proposal gets this reason.
    ///
    /// # Errors
    /// Returns [`StoreError::LeaseLost`] if someone else is evaluating it now.
    pub fn reject_candidate(&self, lease: &CandidateLease, reason: &str) -> Result<(), StoreError> {
        self.decide(lease, false, reason)
    }

    /// Records that a structure passed, and why.
    ///
    /// # Errors
    /// As [`Self::reject_candidate`].
    pub fn accept_candidate(&self, lease: &CandidateLease, reason: &str) -> Result<(), StoreError> {
        self.decide(lease, true, reason)
    }

    fn decide(
        &self,
        CandidateLease(lease): &CandidateLease,
        accepted: bool,
        reason: &str,
    ) -> Result<(), StoreError> {
        held(self.lock().execute(
            "UPDATE candidate SET accepted = ?, reason = ?, decided_ms = ?
             WHERE row = ? AND attempt = ? AND accepted IS NULL",
            params![accepted, reason, now(), lease.row, lease.attempt],
        )?)
    }
}

/// A database of known structures.
pub trait Reference: Send + Sync {
    /// Its name.
    fn name(&self) -> &str;

    /// The structure's record there, if it has one.
    ///
    /// # Errors
    /// Returns why the question could not be answered.
    fn find(&self, structure: &StructureKey) -> Result<Option<String>, String>;
}

/// Whether a structure may be presented as new.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Novelty {
    /// It exists already.
    Known {
        /// The database that has it.
        reference: String,
        /// Its record there.
        record: String,
    },
    /// None of the databases has it. That is all this says.
    NotFound {
        /// The databases.
        searched: Vec<String>,
    },
    /// Not every database answered, or none was asked, so nothing can be claimed.
    Unknown {
        /// What went wrong.
        problems: Vec<String>,
    },
}

/// Looks for a structure in every database.
#[must_use]
pub fn check_novelty(structure: &StructureKey, references: &[&dyn Reference]) -> Novelty {
    let (mut searched, mut problems) = (Vec::new(), Vec::new());
    for reference in references {
        let name = reference.name().to_owned();
        match reference.find(structure) {
            Ok(Some(record)) => {
                return Novelty::Known {
                    reference: name,
                    record,
                };
            }
            Ok(None) => searched.push(name),
            Err(problem) => problems.push(format!("{name}: {problem}")),
        }
    }
    if references.is_empty() {
        problems.push("no database was searched".into());
    }
    if problems.is_empty() {
        Novelty::NotFound { searched }
    } else {
        Novelty::Unknown { problems }
    }
}
