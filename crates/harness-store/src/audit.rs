//! Signing the audit log, so that later changes to it are noticed.
//!
//! Each signature covers its entry and the signature before it. Someone who may use the user's
//! account can also read the key and sign a false log; this is about everyone else.

use crate::{Database, StoreError};
use aws_lc_rs::{
    rand,
    signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey},
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// What a check of the audit log found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditState {
    /// Entries with a valid signature.
    pub signed: u64,
    /// Entries from before the log was signed. The first signature covers them too.
    pub unsigned: u64,
    /// The newest signature. Note it elsewhere to find out later whether the end was cut off by
    /// someone who also reset the database's counter, which the log itself cannot show.
    pub newest: Option<Vec<u8>>,
}

/// What is in the key's file.
#[derive(Serialize, Deserialize)]
struct Saved {
    /// The secret, 32 bytes.
    seed: Vec<u8>,
    /// Entries up to this one were there before the key.
    unsigned_until: i64,
}

pub struct Signer {
    pair: Ed25519KeyPair,
    unsigned_until: i64,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signer")
    }
}

struct Line {
    id: i64,
    at_ms: i64,
    actor: String,
    action: String,
    detail: String,
    signature: Option<Vec<u8>>,
}

const LINES: &str = "SELECT id, at_ms, actor, action, detail, signature FROM audit ORDER BY id";

impl Line {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            at_ms: row.get(1)?,
            actor: row.get(2)?,
            action: row.get(3)?,
            detail: row.get(4)?,
            signature: row.get(5)?,
        })
    }

    /// The entry after `previous`. With lengths, so that nothing can move from one field to
    /// another.
    fn message(&self, previous: &[u8]) -> Vec<u8> {
        let mut message = b"rizy audit 1".to_vec();
        let (id, at_ms) = (self.id.to_be_bytes(), self.at_ms.to_be_bytes());
        let (actor, action) = (self.actor.as_bytes(), self.action.as_bytes());
        for part in [previous, &id, &at_ms, actor, action, self.detail.as_bytes()] {
            message.extend((part.len() as u64).to_be_bytes());
            message.extend(part);
        }
        message
    }

    /// Stands for this unsigned entry and all before it.
    fn digest(&self, previous: &[u8]) -> Vec<u8> {
        harness_types::ContentHash::of(&self.message(previous))
            .to_string()
            .into_bytes()
    }
}

impl Signer {
    /// Reads the key beside the database, or makes one if nothing was ever signed. The caller
    /// holds the database's lock, so that two processes cannot both make one.
    pub fn open(database: &Path, connection: &Connection) -> Result<Self, StoreError> {
        let path = database.with_file_name("audit.key");
        let unusable = |reason: String| StoreError::AuditKey {
            path: path.clone(),
            reason,
        };
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let find = "SELECT EXISTS (SELECT 1 FROM audit WHERE signature IS NOT NULL)";
                if connection.query_row(find, [], |row| row.get(0))? {
                    return Err(unusable("it is missing, but entries were signed".into()));
                }
                let find = "SELECT coalesce(max(id), 0) FROM audit";
                let mut seed = vec![0; 32];
                rand::fill(&mut seed).map_err(|_| unusable("no random numbers".into()))?;
                let saved = Saved {
                    seed,
                    unsigned_until: connection.query_row(find, [], |row| row.get(0))?,
                };
                let text = serde_json::to_vec(&saved)?;
                save(&path, &text).map_err(|error| unusable(error.to_string()))?;
                text
            }
            Err(error) => return Err(unusable(error.to_string())),
        };
        let saved = serde_json::from_slice::<Saved>(&text);
        let saved = saved.map_err(|_| unusable("it is damaged".into()))?;
        let pair = Ed25519KeyPair::from_seed_unchecked(&saved.seed);
        Ok(Self {
            pair: pair.map_err(|_| unusable("it is damaged".into()))?,
            unsigned_until: saved.unsigned_until,
        })
    }
}

/// Writes a file that only the user can read, completely or not at all.
fn save(path: &Path, content: &[u8]) -> io::Result<()> {
    let folder = match path.parent() {
        Some(folder) if !folder.as_os_str().is_empty() => folder.to_owned(),
        _ => PathBuf::from("."),
    };
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(content)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    Ok(())
}

impl Database {
    /// Adds a signed line to the audit log, which nothing can change unnoticed afterwards.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it could not be written.
    pub fn audit(&self, actor: &str, action: &str, detail: &Value) -> Result<(), StoreError> {
        let mut connection = self.lock();
        // Nobody else can add a line between reading the last one and adding this.
        let adding = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let find = "SELECT signature FROM audit ORDER BY id DESC LIMIT 1";
        let last: Option<Option<Vec<u8>>> =
            adding.query_row(find, [], |row| row.get(0)).optional()?;
        let previous = match last {
            None => Vec::new(),
            Some(Some(signature)) => signature,
            // The first signature stands for all the lines that have none.
            Some(None) => {
                let mut lines = adding.prepare(LINES)?;
                let mut digest = Vec::new();
                for line in lines.query_map([], Line::read)? {
                    digest = line?.digest(&digest);
                }
                digest
            }
        };
        let find = "SELECT coalesce(max(seq), 0) + 1 FROM sqlite_sequence WHERE name = 'audit'";
        let line = Line {
            id: adding.query_row(find, [], |row| row.get(0))?,
            at_ms: crate::database::now(),
            actor: actor.into(),
            action: action.into(),
            detail: detail.to_string(),
            signature: None,
        };
        let signature = self.signer.pair.sign(&line.message(&previous));
        adding.execute(
            "INSERT INTO audit (id, at_ms, actor, action, detail, signature)
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                line.id,
                line.at_ms,
                line.actor,
                line.action,
                line.detail,
                signature.as_ref()
            ],
        )?;
        Ok(adding.commit()?)
    }

    /// Checks every signature of the audit log.
    ///
    /// # Errors
    /// Returns [`StoreError::AuditChanged`] with the first entry that is not as it was written.
    pub fn verify_audit(&self) -> Result<AuditState, StoreError> {
        let connection = self.lock();
        let key = UnparsedPublicKey::new(&ED25519, self.signer.pair.public_key().as_ref());
        let mut state = AuditState {
            signed: 0,
            unsigned: 0,
            newest: None,
        };
        let (mut previous, mut last) = (Vec::new(), 0);
        let mut lines = connection.prepare(LINES)?;
        for line in lines.query_map([], Line::read)? {
            let line = line?;
            let changed = StoreError::AuditChanged { entry: line.id };
            // The database counts without gaps, so a gap is where entries were removed.
            if line.id != last + 1 {
                return Err(changed);
            }
            last = line.id;
            let Some(signature) = &line.signature else {
                if state.signed > 0 || line.id > self.signer.unsigned_until {
                    return Err(changed);
                }
                previous = line.digest(&previous);
                state.unsigned += 1;
                continue;
            };
            if key.verify(&line.message(&previous), signature).is_err() {
                return Err(changed);
            }
            previous.clone_from(signature);
            state.signed += 1;
            state.newest = line.signature;
        }
        // It also remembers how far it has counted.
        let find = "SELECT coalesce(max(seq), 0) FROM sqlite_sequence WHERE name = 'audit'";
        let counted: i64 = connection.query_row(find, [], |row| row.get(0))?;
        if counted != last {
            return Err(StoreError::AuditChanged { entry: last + 1 });
        }
        Ok(state)
    }
}
