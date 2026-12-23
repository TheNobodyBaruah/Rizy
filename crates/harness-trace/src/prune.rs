use crate::{
    Line, TraceConfig, TraceError, Traces, io_error,
    read::{VERDICTS, each_line, names},
};
use harness_store::{ContentHash, Database, Id};
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions, TryLockError},
    thread,
    time::Duration,
};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// Keeps a session's trace from being deleted, for as long as it exists.
#[derive(Debug)]
pub struct Hold {
    _lock: File,
}

/// A file that was deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pruned {
    /// The file, as `session/name`.
    pub file: String,
    /// Why.
    pub reason: String,
}

/// A trace file that may be deleted.
struct Segment {
    name: String,
    session: Id,
    started_ms: i64,
    bytes: u64,
    references: HashSet<ContentHash>,
}

impl Traces {
    /// Keeps a session's trace while it is being graded.
    ///
    /// # Errors
    /// Returns [`TraceError`] if the session has no trace.
    pub fn hold(&self, session: Id) -> Result<Hold, TraceError> {
        // Not while something is being deleted.
        let _lock = shared_lock(self)?;
        let file = self.lock_file(&format!("{session}/hold"))?;
        file.lock_shared()
            .map_err(|error| io_error("hold", error))?;
        Ok(Hold { _lock: file })
    }

    /// Deletes the oldest files until everything left is young and small enough. Sessions that
    /// are held or being recorded are left alone. Every deletion is written to the audit log.
    ///
    /// # Errors
    /// Returns [`TraceError::Busy`] if a step is being recorded, or another error if a file or
    /// the database fails.
    pub fn prune(
        &self,
        config: &TraceConfig,
        now_ms: i64,
        audit: &Database,
    ) -> Result<Vec<Pruned>, TraceError> {
        let _lock = self.exclusive()?;
        let mut segments = self.segments()?;
        let oldest = now_ms - i64::from(config.retain_days) * DAY_MS;
        let mut gone = Vec::new();
        for segment in segments.extract_if(.., |segment| segment.started_ms < oldest) {
            let reason = format!("older than {} days", config.retain_days);
            gone.push((segment, reason));
        }
        let (mut pruned, mut kept) = (Vec::new(), Vec::new());
        for (segment, reason) in gone {
            match self.delete(&segment, &reason, audit)? {
                Some(done) => pruned.push(done),
                None => kept.push(segment),
            }
        }
        let sizes: HashMap<_, _> = self.content().list()?.into_iter().collect();
        #[allow(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "the setting is checked, and a cast saturates"
        )]
        let limit = (config.retain_max_gb * 1e9).round() as u64;
        // How many of the remaining files need each content.
        let mut users: HashMap<ContentHash, usize> = HashMap::new();
        for hash in segments
            .iter()
            .chain(&kept)
            .flat_map(|segment| &segment.references)
        {
            *users.entry(*hash).or_default() += 1;
        }
        let size = |hash: &ContentHash| sizes.get(hash).copied().unwrap_or(0);
        let mut total = segments
            .iter()
            .chain(&kept)
            .map(|segment| segment.bytes)
            .sum::<u64>()
            + users.keys().map(size).sum::<u64>();
        for segment in segments {
            if total <= limit {
                break;
            }
            let reason = format!("more than {} GB in all", config.retain_max_gb);
            if let Some(done) = self.delete(&segment, &reason, audit)? {
                pruned.push(done);
                total -= segment.bytes;
                for hash in &segment.references {
                    if let Some(count) = users.get_mut(hash) {
                        *count -= 1;
                        total -= if *count == 0 { size(hash) } else { 0 };
                    }
                }
            }
        }
        self.sweep()?;
        self.sweep_scratch()?;
        Ok(pruned)
    }

    /// Deletes what a replay left behind when its process died: a day is far longer than any
    /// replay takes.
    fn sweep_scratch(&self) -> Result<(), TraceError> {
        for name in names(self.root())? {
            let path = self.root().join(&name);
            let changed = fs::metadata(&path).and_then(|data| data.modified()).ok();
            let age = changed.and_then(|at| at.elapsed().ok());
            let is_old = age.is_some_and(|age| age.as_secs() > 24 * 60 * 60);
            if name.starts_with("replay-") && is_old {
                fs::remove_dir_all(&path).map_err(|error| io_error(&name, error))?;
            }
        }
        Ok(())
    }

    /// Deletes everything that was recorded of a session.
    ///
    /// # Errors
    /// Returns [`TraceError::InUse`] and deletes nothing if the session is held or being
    /// recorded.
    pub fn forget(&self, session: Id, audit: &Database) -> Result<Vec<Pruned>, TraceError> {
        let _lock = self.exclusive()?;
        let mut segments = self.segments()?;
        segments.retain(|segment| segment.session == session);
        for segment in &segments {
            if !self.is_free(segment)? {
                return Err(TraceError::InUse(session));
            }
        }
        let mut pruned = Vec::new();
        for segment in segments {
            pruned.extend(self.delete(&segment, "the user asked for it", audit)?);
        }
        self.sweep()?;
        Ok(pruned)
    }

    /// All segments, oldest first.
    fn segments(&self) -> Result<Vec<Segment>, TraceError> {
        let mut segments = Vec::new();
        for name in self.files(None)? {
            let Some((folder, file)) = name.split_once('/') else {
                continue;
            };
            let Ok(session) = folder.parse() else {
                continue;
            };
            if file == VERDICTS {
                continue;
            }
            let path = self.root().join(&name);
            let modified = fs::metadata(&path).map_err(|error| io_error(&name, error))?;
            let (mut started_ms, mut references) = (0, HashSet::new());
            each_line(self.root(), &name, 0, |_, line| {
                match line {
                    Line::Segment(segment) => started_ms = segment.started_ms,
                    Line::Step(step) => references.extend(step.references()),
                    _ => {}
                }
                Ok(())
            })?;
            let bytes = modified.len();
            segments.push(Segment {
                name,
                session,
                started_ms,
                bytes,
                references,
            });
        }
        Ok(segments)
    }

    /// Whether nobody is recording the segment or holding its session.
    fn is_free(&self, segment: &Segment) -> Result<bool, TraceError> {
        for name in [&segment.name, &format!("{}/hold", segment.session)] {
            let file = self.lock_file(name)?;
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(false),
                Err(TryLockError::Error(error)) => return Err(io_error(name, error)),
            }
        }
        Ok(true)
    }

    /// Deletes a segment if that is allowed. The log comes first, so that nothing vanishes
    /// without a trace.
    fn delete(
        &self,
        segment: &Segment,
        reason: &str,
        audit: &Database,
    ) -> Result<Option<Pruned>, TraceError> {
        if !self.is_free(segment)? {
            return Ok(None);
        }
        let detail = json!({ "file": segment.name, "bytes": segment.bytes, "reason": reason });
        audit.audit("rizy", "deleted a trace", &detail)?;
        let path = self.root().join(&segment.name);
        fs::remove_file(path).map_err(|error| io_error(&segment.name, error))?;
        let folder = segment.session.to_string();
        let left = self.files(Some(segment.session))?;
        if left.iter().all(|name| name.ends_with(VERDICTS)) {
            let path = self.root().join(&folder);
            fs::remove_dir_all(path).map_err(|error| io_error(folder, error))?;
        }
        Ok(Some(Pruned {
            file: segment.name.clone(),
            reason: reason.into(),
        }))
    }

    /// Deletes content that no remaining step refers to.
    fn sweep(&self) -> Result<(), TraceError> {
        let segments = self.segments()?;
        let used: HashSet<_> = segments
            .iter()
            .flat_map(|segment| &segment.references)
            .collect();
        for (hash, _) in self.content().list()? {
            if !used.contains(&hash) {
                self.content().remove(hash)?;
            }
        }
        Ok(())
    }

    /// Waits a while for steps that are being recorded.
    fn exclusive(&self) -> Result<File, TraceError> {
        let file = self.lock_file("lock")?;
        for _ in 0..100 {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(20)),
                Err(TryLockError::Error(error)) => return Err(io_error("lock", error)),
            }
        }
        Err(TraceError::Busy)
    }

    fn lock_file(&self, name: &str) -> Result<File, TraceError> {
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        options
            .open(self.root().join(name))
            .map_err(|error| io_error(name, error))
    }
}

/// Held during a step, since its content is stored before the step refers to it.
pub fn shared_lock(traces: &Traces) -> Result<File, TraceError> {
    let file = traces.lock_file("lock")?;
    file.lock_shared()
        .map_err(|error| io_error("lock", error))?;
    Ok(file)
}
