//! Keeping track of jobs, also across restarts (FR-7.2).

use crate::{
    AskAbove, Backend, BackendError, Expense, Finished, JobSpec, Launch, LaunchId, Look, Price,
    Question, State,
    approval::{Asked, Spent},
    spec::CHECKPOINT,
};
use harness_sandbox::AuditLog;
use harness_store::{
    ContentHash, ContentStore, DataClass, Database, Id, JobLease, StoreError, create_folder,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    task::{self, JoinSet},
    time::{Instant, sleep, timeout},
};

/// How often to look for new jobs, and whether one was cancelled.
const NOTICE: Duration = Duration::from_millis(500);

/// The longest pause between two attempts to get a computer.
const LONGEST_PAUSE: Duration = Duration::from_secs(15 * 60);

/// Bytes that one call returns of a log.
const PART: u64 = 1 << 20;

/// How often our own code may crash with a job before the job is given up.
const CRASHES: u32 = 3;

/// How often a place may lose a job before a chunk is finished. After that the job is given up.
const LOSSES: u32 = 20;

/// Bytes kept of the log of a job, of all its launches together.
const LONGEST_LOG: u64 = 64 << 20;

/// Who acts, for the audit log.
const ACTOR: &str = "jobs";

/// How jobs are run.
#[derive(Clone, Debug)]
pub struct Settings {
    /// The backend for new jobs. Jobs that were submitted before stay where they are.
    pub backend: String,
    /// How long a job stays claimed if this process dies. It is renewed long before that.
    pub lease: Duration,
    /// Jobs at the same time, for each backend.
    pub at_once: usize,
    /// Jobs that can take or cost more than this wait for the user's approval.
    pub ask_above: AskAbove,
}

/// Why a job was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum SubmitError {
    /// It can never run as described.
    #[error("the job was refused: {0}")]
    Refused(String),
    /// Its data may not leave this computer.
    #[error(
        "the job was refused: its data is proprietary, or nobody has said how sensitive it is, and \
         {backend} is not on this computer. The data class of the session and of the inputs decides \
         that, not the job"
    )]
    Protected {
        /// Where it would have run.
        backend: String,
    },
    /// It needs the user's approval, but that could not be written to the audit log.
    #[error("the job was refused: {0}")]
    Unaudited(String),
    /// An input is missing or damaged, or the job could not be written down.
    #[error("the job was not stored: {0}")]
    Store(#[from] StoreError),
}

/// How a job ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ending {
    /// Its program ended with code 0, and all outputs are there.
    Succeeded,
    /// Something went wrong.
    Failed {
        /// What.
        reason: String,
    },
    /// The program was stopped at its time limit.
    TimedOut,
    /// The user said no.
    NotApproved,
    /// Someone cancelled it.
    Cancelled,
    /// It was not done in time, waiting included.
    Expired,
}

/// All that is left of a job.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobEnd {
    /// How it ended.
    pub ending: Ending,
    /// Its outputs by name. Without chunks there are none unless it succeeded. With chunks, those
    /// of all finished ones are here, such as `07/path`, and the latest `checkpoint`.
    pub outputs: BTreeMap<String, ContentHash>,
    /// What its program wrote, if it wrote anything.
    pub log: Option<ContentHash>,
    /// Why the log is missing or not complete, if it could not be written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_lost: Option<String>,
    /// How often its program was started. Each chunk needs a start.
    pub launches: u32,
    /// How many chunks were finished.
    #[serde(default)]
    pub finished_chunks: u32,
    /// Which backend ran it.
    pub backend: String,
    /// Where and how protected it ran.
    pub place: Value,
}

/// How far a job is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
    /// It has not been started.
    Waiting,
    /// It waits for the user. Nothing of it runs or costs anything.
    NeedsApproval {
        /// What the user has to decide.
        question: Question,
        /// How many chunks are finished.
        finished_chunks: u32,
    },
    /// It was started, and nobody has seen its end yet.
    Running {
        /// How often its program was started. Each chunk needs a start.
        launches: u32,
        /// How many chunks are finished. The job says how many there are.
        finished_chunks: u32,
    },
    /// It is over.
    Ended(JobEnd),
}

/// What is known about a job.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobStatus {
    /// What was submitted.
    pub spec: JobSpec,
    /// How far it is.
    pub state: JobState,
    /// What the next chunk continues from, or the last state if it is over.
    pub checkpoint: Option<ContentHash>,
    /// Why it does not get on at the moment, for the user. It is tried again by itself.
    pub waits_because: Option<String>,
}

/// What the database keeps of a job from the start.
#[derive(Serialize, Deserialize)]
struct Submitted {
    spec: JobSpec,
    /// Milliseconds since 1970.
    at_ms: u64,
}

impl Submitted {
    fn expires_ms(&self) -> u64 {
        let limit = u64::try_from(self.spec.expires_after.as_millis()).unwrap_or(u64::MAX);
        self.at_ms.saturating_add(limit)
    }
}

/// What it keeps of its progress. Earlier versions did not write all of this.
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Progress {
    /// The latest start, written down before it happens. 0 means none.
    launch: u32,
    /// How many of them did not happen, because there was no free computer.
    not_started: u32,
    /// Why it does not get on at the moment.
    waits_because: Option<String>,
    /// The most that all starts together have cost, in millionths of a US dollar.
    spent_micro_usd: u64,
    /// Whether there was a start that nobody knows the price of, so that the sum is too low.
    is_spent_unknown: bool,
    /// Whether the latest start is done with, because its chunk is finished. It only has to be
    /// cleared. This is written together with the chunk, so none is counted twice.
    is_collected: bool,
    /// How many chunks are finished.
    chunks: u32,
    /// Their outputs.
    outputs: BTreeMap<String, ContentHash>,
    /// What the latest of them left.
    checkpoint: Option<ContentHash>,
    /// How often the job was lost since then.
    losses: u32,
    /// How long the log was before that.
    log_start: u64,
    /// Why the log is not kept any more.
    log_lost: Option<String>,
    /// Set once the job is over. After that only cleaning up is left.
    end: Option<JobEnd>,
}

impl Progress {
    /// How often the program was started.
    fn launches(&self) -> u32 {
        self.launch.saturating_sub(self.not_started)
    }

    fn spent(&self) -> Spent {
        Spent {
            launches: self.launches(),
            chunks: self.chunks,
            micro_usd: (!self.is_spent_unknown).then_some(self.spent_micro_usd),
        }
    }
}

/// All jobs. Several processes can use the same database: each job belongs to one at a time.
pub struct Jobs {
    database: Arc<Database>,
    content: ContentStore,
    audit: Arc<dyn AuditLog>,
    logs: PathBuf,
    settings: Settings,
    backends: Vec<Arc<dyn Backend>>,
}

impl Jobs {
    /// Keeps logs of running jobs in the folder `logs`, creating it if necessary.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if that is impossible.
    pub fn new(
        database: Arc<Database>,
        content: ContentStore,
        audit: Arc<dyn AuditLog>,
        logs: &Path,
        settings: Settings,
    ) -> Result<Self, StoreError> {
        create_folder(logs).map_err(|source| at(logs, source))?;
        Ok(Self {
            database,
            content,
            audit,
            logs: logs.into(),
            settings,
            backends: Vec::new(),
        })
    }

    /// Adds a place where jobs can run.
    #[must_use]
    pub fn with_backend(mut self, backend: Arc<dyn Backend>) -> Self {
        self.backends.push(backend);
        self
    }

    /// Checks a job and writes it down. [`Self::work`] runs it, in this process or another. If it
    /// is above the limits, it first waits for an [`Approver`](crate::Approver).
    ///
    /// # Errors
    /// Returns [`SubmitError`] if it cannot run where the settings say. It never runs elsewhere
    /// instead.
    pub async fn submit(&self, spec: JobSpec) -> Result<Id, SubmitError> {
        let name = &self.settings.backend;
        let backend = self.backends.iter().find(|one| one.name() == name);
        let backend = backend
            .ok_or_else(|| SubmitError::Refused(format!("there is no backend called {name}")))?;
        spec.check().map_err(SubmitError::Refused)?;
        if !backend.takes_private()
            && !matches!(spec.data_class, Some(class) if class < DataClass::Proprietary)
        {
            let backend = name.clone();
            return Err(SubmitError::Protected { backend });
        }
        backend.accept(&spec).map_err(SubmitError::Refused)?;
        let (content, inputs) = (self.content.clone(), spec.inputs.clone());
        blocking(move || {
            let mut hashes = inputs.values();
            hashes.try_for_each(|hash| content.file(*hash).map(drop))
        })
        .await?;
        let price = match backend.price(&spec).await {
            Ok(price) => price,
            Err(BackendError::Refused(reason)) => return Err(SubmitError::Refused(reason)),
            // Then the user is asked, as it could cost something.
            Err(BackendError::Later(_) | BackendError::Busy(_)) => Price::Unknown,
        };
        let spent = Progress::default().spent();
        let expense = spent
            .must_ask(&spec, price, self.settings.ask_above, None)
            .then(|| spent.expense(&spec, price));
        let submitted = Submitted { spec, at_ms: now() };
        let until_ms = submitted.expires_ms();
        let submitted = serde_json::to_value(submitted).map_err(StoreError::from)?;
        let kind = kind(&**backend);
        let Some(expense) = expense else {
            return Ok(self.database.add_job(&kind, &submitted)?);
        };
        let asked = asked(&**backend, expense)?;
        let held = self
            .database
            .add_held_job(&kind, &submitted, &asked, until_ms);
        let (id, _) = held?;
        if let Err(reason) = self.note_request(id, &**backend, expense) {
            self.database.cancel_job(id)?;
            return Err(SubmitError::Unaudited(reason));
        }
        Ok(id)
    }

    fn note_request(&self, id: Id, backend: &dyn Backend, expense: Expense) -> Result<(), String> {
        let detail = json!({
            "job": id.to_string(),
            "backend": backend.name(),
            "seconds": expense.time.as_secs(),
            "micro_usd": expense.micro_usd,
            "spent_micro_usd": expense.spent_micro_usd,
            "launches": expense.launches,
        });
        let written = self.audit.write(ACTOR, "approval_requested", &detail);
        written.map_err(|error| format!("the audit log cannot be written: {error}"))
    }

    /// How a job is doing.
    ///
    /// # Errors
    /// Returns [`StoreError`] if there is no such job or it cannot be read.
    pub fn status(&self, id: Id) -> Result<JobStatus, StoreError> {
        let job = self.database.job(id)?.ok_or(StoreError::UnknownJob(id))?;
        let submitted: Submitted = serde_json::from_value(job.input)?;
        let progress = job.checkpoint.map(serde_json::from_value).transpose()?;
        let progress: Progress = progress.unwrap_or_default();
        let open = self.database.open_questions()?;
        let open = open.into_iter().find(|question| question.job == id);
        let state = match job.result {
            Some(end) => JobState::Ended(serde_json::from_value(end)?),
            None if let Some(question) = open => JobState::NeedsApproval {
                question: Question::read(question)?,
                finished_chunks: progress.chunks,
            },
            None if progress.launches() == 0 => JobState::Waiting,
            None => JobState::Running {
                launches: progress.launches(),
                finished_chunks: progress.chunks,
            },
        };
        Ok(JobStatus {
            spec: submitted.spec,
            state,
            checkpoint: progress.checkpoint,
            waits_because: progress.waits_because,
        })
    }

    /// What the program wrote after the first `from` bytes, at most 1 MB at a time. If the job had
    /// to be started again, the log goes on after what the earlier start wrote.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if the log cannot be read.
    pub fn log(&self, id: Id, from: u64) -> Result<Vec<u8>, StoreError> {
        let path = self.log_file(id);
        let read = || -> io::Result<Vec<u8>> {
            let mut file = fs::File::open(&path)?;
            file.seek(SeekFrom::Start(from))?;
            let mut part = Vec::new();
            file.take(PART).read_to_end(&mut part)?;
            Ok(part)
        };
        match read() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            read => read.map_err(|error| at(&path, error)),
        }
    }

    /// What the user has decided about a job, oldest first: which question, and whether it was a yes.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it cannot be read.
    pub fn decisions(&self, id: Id) -> Result<Vec<(Id, bool)>, StoreError> {
        let questions = self.database.questions_of(id)?.into_iter();
        let decided = questions.filter_map(|one| one.granted.map(|granted| (one.id, granted)));
        Ok(decided.collect())
    }

    /// Asks for a job to be stopped. That happens as soon as whoever works on it notices.
    ///
    /// # Errors
    /// Returns [`StoreError`] if that could not be written down.
    pub fn cancel(&self, id: Id) -> Result<(), StoreError> {
        self.database.cancel_job(id)
    }

    /// Runs jobs, also those that an earlier process left unfinished. It ends only if
    /// something cannot be stored, such as on a full disk. Dropping the future stops the work; the jobs can be continued later.
    ///
    /// # Errors
    /// Returns the [`StoreError`] that made it impossible to go on.
    pub async fn work(self: Arc<Self>) -> Result<(), StoreError> {
        let mut running = JoinSet::new();
        let mut places = HashMap::new();
        let mut crashes = HashMap::<Id, u32>::new();
        loop {
            for backend in &self.backends {
                while places
                    .values()
                    .filter(|(name, _)| name == backend.name())
                    .count()
                    < self.settings.at_once
                {
                    let job = self
                        .database
                        .claim_job(&kind(&**backend), self.settings.lease)?;
                    let Some(job) = job else { break };
                    // It guards the claim from here on, even if the task never begins.
                    let held = Held {
                        jobs: Arc::clone(&self),
                        backend: Arc::clone(backend),
                        id: job.id,
                        lease: job.lease,
                        renewed: Instant::now(),
                        progress: Progress::default(),
                        place: Value::Null,
                        was_seen: false,
                    };
                    let has_crashed = crashes.get(&job.id).is_some_and(|times| *times >= CRASHES);
                    let task = if has_crashed {
                        running.spawn(held.give_up(job.checkpoint))
                    } else {
                        running.spawn(held.supervise(job.input, job.checkpoint))
                    };
                    places.insert(task.id(), (backend.name().to_owned(), job.id));
                }
            }
            let Ok(Some(ended)) = timeout(NOTICE, async {
                let ended = running.join_next_with_id().await;
                if ended.is_none() {
                    std::future::pending::<()>().await;
                }
                ended
            })
            .await
            else {
                continue;
            };
            match ended {
                Ok((task, result)) => {
                    places.remove(&task);
                    match result {
                        // Another process has it now.
                        Ok(()) | Err(StoreError::LeaseLost) => {}
                        Err(error) => return Err(error),
                    }
                }
                // It crashed. The others go on, and it is tried again when its claim runs out.
                Err(error) => {
                    if let Some((_, job)) = places.remove(&error.id()) {
                        *crashes.entry(job).or_default() += 1;
                    }
                }
            }
        }
    }

    fn log_file(&self, id: Id) -> PathBuf {
        self.logs.join(format!("{id}.log"))
    }

    fn log_length(&self, id: Id) -> Result<u64, StoreError> {
        let path = self.log_file(id);
        match fs::metadata(&path) {
            Ok(file) => Ok(file.len()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(at(&path, error)),
        }
    }

    fn append(&self, id: Id, part: &[u8]) -> Result<(), StoreError> {
        if part.is_empty() {
            return Ok(());
        }
        let path = self.log_file(id);
        let file = OpenOptions::new().create(true).append(true).open(&path);
        let written = file.and_then(|mut file| file.write_all(part));
        written.map_err(|error| at(&path, error))
    }
}

/// A job that this process has claimed. Dropping it hands the job back.
struct Held {
    jobs: Arc<Jobs>,
    backend: Arc<dyn Backend>,
    id: Id,
    lease: JobLease,
    renewed: Instant,
    progress: Progress,
    place: Value,
    /// Whether the latest start worked, as far as this process knows.
    was_seen: bool,
}

impl Held {
    /// Ends a job that our own code cannot deal with.
    async fn give_up(mut self, checkpoint: Option<Value>) -> Result<(), StoreError> {
        let progress = checkpoint.and_then(|state| serde_json::from_value(state).ok());
        self.progress = progress.unwrap_or_default();
        let reason = "Rizy itself crashed several times while working on it".into();
        self.end(Ending::Failed { reason }, BTreeMap::new()).await
    }

    /// Takes the job to its end.
    async fn supervise(
        mut self,
        input: Value,
        checkpoint: Option<Value>,
    ) -> Result<(), StoreError> {
        let (jobs, backend) = (Arc::clone(&self.jobs), Arc::clone(&self.backend));
        let submitted = serde_json::from_value::<Submitted>(input);
        let progress = checkpoint.map(serde_json::from_value).transpose();
        let (submitted, progress) = match (submitted, progress) {
            (Ok(submitted), Ok(progress)) => (submitted, progress.unwrap_or_default()),
            (Err(error), _) | (_, Err(error)) => {
                let reason = format!("what was stored of it cannot be read: {error}");
                return self.end(Ending::Failed { reason }, BTreeMap::new()).await;
            }
        };
        self.progress = progress;
        if self.progress.end.is_some() {
            return self.conclude().await;
        }
        let expires_ms = submitted.expires_ms();
        let spec = Arc::new(submitted.spec);
        self.place = backend.place(&spec);
        let nothing = BTreeMap::new;
        let mut next_look = Instant::now();
        // Starts that come to nothing are repeated less and less often.
        let mut pause = backend.poll_every();
        let mut next_start = Instant::now();
        loop {
            self.renew()?;
            let is_cancelled = jobs
                .database
                .job(self.id)?
                .is_none_or(|job| job.is_cancelled);
            if is_cancelled {
                return self.end(Ending::Cancelled, nothing()).await;
            }
            if now() >= expires_ms {
                return self.end(Ending::Expired, nothing()).await;
            }
            if Instant::now() >= next_look {
                next_look = Instant::now() + backend.poll_every();
                let nothing_there = Look {
                    log: Vec::new(),
                    state: State::Missing,
                };
                let look = match self.launch_id() {
                    // Before the next chunk starts, nothing may be left of the last one.
                    Some(id) if self.progress.is_collected => {
                        match self.keeping(backend.clear(id)).await? {
                            Ok(()) | Err(BackendError::Refused(_)) => Ok(nothing_there),
                            Err(later) => Err(later),
                        }
                    }
                    Some(id) => {
                        let from = self.log_length();
                        let from = from.saturating_sub(self.progress.log_start);
                        self.keeping(backend.look(id, from)).await?
                    }
                    None => Ok(nothing_there),
                };
                match look {
                    Err(BackendError::Later(reason) | BackendError::Busy(reason)) => {
                        self.wait_because(Some(reason))?;
                    }
                    Err(BackendError::Refused(reason)) => {
                        return self.end(Ending::Failed { reason }, nothing()).await;
                    }
                    Ok(Look { log, state }) => {
                        self.keep_log(&log);
                        if state != State::Missing {
                            self.wait_because(None)?;
                            pause = backend.poll_every();
                            next_start = Instant::now();
                        }
                        match state {
                            State::Missing => {
                                if std::mem::take(&mut self.was_seen) {
                                    self.progress.losses += 1;
                                }
                                if self.progress.losses >= LOSSES {
                                    let reason = format!(
                                        "it was interrupted {LOSSES} times without finishing \
                                         anything. It may need shorter chunks"
                                    );
                                    return self.end(Ending::Failed { reason }, nothing()).await;
                                }
                                if Instant::now() < next_start {
                                    next_look = next_start;
                                    continue;
                                }
                                let price = match self.keeping(backend.price(&spec)).await? {
                                    Ok(price) => price,
                                    // The user can still change whatever it is.
                                    Err(
                                        BackendError::Refused(reason)
                                        | BackendError::Later(reason)
                                        | BackendError::Busy(reason),
                                    ) => {
                                        self.wait_because(Some(reason))?;
                                        continue;
                                    }
                                };
                                match self.permission(&spec, price)? {
                                    Permission::Given => {}
                                    Permission::Refused => {
                                        return self.end(Ending::NotApproved, nothing()).await;
                                    }
                                    Permission::Needed(expense) => {
                                        let noted = jobs.note_request(self.id, &*backend, expense);
                                        if let Err(reason) = noted {
                                            let ending = Ending::Failed { reason };
                                            return self.end(ending, nothing()).await;
                                        }
                                        self.save()?;
                                        let asked = asked(&*backend, expense)?;
                                        let database = &jobs.database;
                                        database.hold_job(&self.lease, &asked, expires_ms)?;
                                        return Ok(());
                                    }
                                }
                                if let Err(reason) = self.launch(&spec, price).await? {
                                    return self.end(Ending::Failed { reason }, nothing()).await;
                                }
                                next_start = Instant::now() + pause;
                                pause = LONGEST_PAUSE.min(pause * 2);
                            }
                            State::Running => self.was_seen = true,
                            // There can be more of the log.
                            State::Ended(_)
                                if !log.is_empty() && self.progress.log_lost.is_none() =>
                            {
                                next_look = Instant::now();
                                continue;
                            }
                            State::Ended(Finished::Succeeded { outputs }) => {
                                let Some(chunks) = spec.chunks else {
                                    return self.end(Ending::Succeeded, outputs).await;
                                };
                                if let Err(reason) = self.collect(chunks, outputs) {
                                    return self.end(Ending::Failed { reason }, nothing()).await;
                                }
                                if self.progress.chunks >= chunks {
                                    return self.end(Ending::Succeeded, nothing()).await;
                                }
                                self.save()?;
                                next_look = Instant::now();
                                continue;
                            }
                            State::Ended(Finished::Failed { reason }) => {
                                return self.end(Ending::Failed { reason }, nothing()).await;
                            }
                            State::Ended(Finished::TimedOut) => {
                                return self.end(Ending::TimedOut, nothing()).await;
                            }
                        }
                    }
                }
            }
            let rest = next_look.saturating_duration_since(Instant::now());
            sleep(rest.min(NOTICE).min(jobs.settings.lease / 4)).await;
        }
    }

    /// Whether the job may be started once more. This is asked before every start, also for jobs
    /// that were submitted when other limits or prices held.
    fn permission(&self, spec: &JobSpec, price: Price) -> Result<Permission, StoreError> {
        let mut questions = self.jobs.database.questions_of(self.id)?;
        let granted = match questions.pop() {
            Some(last) if last.granted == Some(false) => return Ok(Permission::Refused),
            Some(last) if last.granted == Some(true) => Some(Question::read(last)?.expense),
            _ => None,
        };
        let spent = self.progress.spent();
        let limit = self.jobs.settings.ask_above;
        Ok(match spent.must_ask(spec, price, limit, granted) {
            true => Permission::Needed(spent.expense(spec, price)),
            false => Permission::Given,
        })
    }

    /// How much of the log there is. Losing the log must not cost the job, nor stop the others.
    fn log_length(&mut self) -> u64 {
        let length = self.jobs.log_length(self.id);
        self.kept(length)
    }

    fn keep_log(&mut self, part: &[u8]) {
        if part.is_empty() || self.progress.log_lost.is_some() {
            return;
        }
        if self.log_length() >= LONGEST_LOG {
            let reason = format!("it is longer than {} MB", LONGEST_LOG >> 20);
            self.progress.log_lost = Some(reason);
            return;
        }
        let written = self.jobs.append(self.id, part);
        self.kept(written);
    }

    /// Notes why something about the log did not work.
    fn kept<T: Default>(&mut self, result: Result<T, StoreError>) -> T {
        result.unwrap_or_else(|error| {
            self.progress.log_lost.get_or_insert(error.to_string());
            T::default()
        })
    }

    /// Notes that the latest launch has finished a chunk.
    fn collect(
        &mut self,
        chunks: u32,
        mut outputs: BTreeMap<String, ContentHash>,
    ) -> Result<(), String> {
        let checkpoint = outputs.remove(CHECKPOINT);
        let checkpoint = checkpoint.ok_or("a chunk was finished without a checkpoint")?;
        let progress = &mut self.progress;
        progress.chunks += 1;
        progress.checkpoint = Some(checkpoint);
        progress.is_collected = true;
        progress.losses = 0;
        self.was_seen = false;
        // With zeros in front, the names are in the order of the chunks.
        let (number, width) = (progress.chunks, chunks.to_string().len());
        let outputs = outputs.into_iter();
        let outputs = outputs.map(|(name, hash)| (format!("{number:0width$}/{name}"), hash));
        progress.outputs.extend(outputs);
        Ok(())
    }

    fn launch_id(&self) -> Option<LaunchId> {
        let (job, number) = (self.id, self.progress.launch);
        (number > 0).then_some(LaunchId { job, number })
    }

    /// Keeps the claim alive. Fails if someone else has the job.
    fn renew(&mut self) -> Result<(), StoreError> {
        let time = self.jobs.settings.lease;
        if self.renewed.elapsed() >= time / 4 {
            self.jobs.database.renew_job(&self.lease, time)?;
            self.renewed = Instant::now();
        }
        Ok(())
    }

    /// Keeps the claim alive while something takes its time.
    async fn keeping<T>(&mut self, work: impl Future<Output = T>) -> Result<T, StoreError> {
        let mut work = std::pin::pin!(work);
        loop {
            match timeout(self.jobs.settings.lease / 4, &mut work).await {
                Ok(done) => return Ok(done),
                Err(_) => self.renew()?,
            }
        }
    }

    fn save(&self) -> Result<(), StoreError> {
        let progress = serde_json::to_value(&self.progress)?;
        self.jobs.database.checkpoint_job(&self.lease, &progress)
    }

    fn write(&self, action: &str, more: Value) -> Result<(), String> {
        let mut detail = self.place.clone();
        if !detail.is_object() {
            detail = json!({});
        }
        if let (Some(detail), Value::Object(more)) = (detail.as_object_mut(), more) {
            detail.insert("job".into(), json!(self.id.to_string()));
            detail.insert("backend".into(), json!(self.backend.name()));
            detail.insert("launch".into(), json!(self.progress.launch));
            detail.extend(more);
        }
        let written = self.jobs.audit.write(ACTOR, action, &detail);
        written.map_err(|error| format!("the audit log cannot be written: {error}"))
    }

    /// Starts the job. The start is written down first, so a crash at any point leaves a name under
    /// which the backend can be asked. Writing it down also proves that the job is still ours.
    async fn launch(
        &mut self,
        spec: &Arc<JobSpec>,
        price: Price,
    ) -> Result<Result<(), String>, StoreError> {
        let before = self.progress.clone();
        self.progress.log_start = self.log_length();
        self.progress.launch += 1;
        // Before the start, so that a crash cannot hide what it cost.
        let spent = &mut self.progress.spent_micro_usd;
        match price {
            Price::Free => {}
            Price::AtMost { micro_usd } => *spent = spent.saturating_add(micro_usd),
            Price::Unknown => self.progress.is_spent_unknown = true,
        }
        self.progress.is_collected = false;
        self.save()?;
        // The program only: arguments can hold what the user pasted.
        let mut started = json!({ "program": spec.program });
        if spec.chunks.is_some() {
            started["chunk"] = json!(self.progress.chunks + 1);
        }
        if let Err(error) = self.write("job_started", started) {
            return Ok(Err(format!("it was not started: {error}")));
        }
        let (job, number) = (self.id, self.progress.launch);
        let launch = Launch {
            id: LaunchId { job, number },
            spec: Arc::new(spec.chunk(self.progress.chunks, self.progress.checkpoint)),
        };
        let backend = Arc::clone(&self.backend);
        Ok(match self.keeping(backend.launch(launch)).await? {
            Ok(()) => {
                self.was_seen = true;
                self.wait_because(None)?;
                Ok(())
            }
            // The next look finds out whether something was started.
            Err(BackendError::Later(reason)) => {
                self.wait_because(Some(reason))?;
                Ok(())
            }
            Err(BackendError::Busy(reason)) => {
                // As if it had never been tried, except that its number is used up.
                self.progress = Progress {
                    launch: number,
                    not_started: before.not_started + 1,
                    waits_because: Some(reason),
                    ..before
                };
                self.save()?;
                if let Err(error) = self.write("job_not_started", json!({})) {
                    return Ok(Err(error));
                }
                Ok(())
            }
            Err(BackendError::Refused(reason)) => Err(reason),
        })
    }

    /// Lets the user see why it does not get on, or that it does again.
    fn wait_because(&mut self, reason: Option<String>) -> Result<(), StoreError> {
        if self.progress.waits_because == reason {
            return Ok(());
        }
        self.progress.waits_because = reason;
        self.save()
    }

    /// Writes down how the job ended, and then cleans up.
    async fn end(
        mut self,
        ending: Ending,
        outputs: BTreeMap<String, ContentHash>,
    ) -> Result<(), StoreError> {
        let log = if self.log_length() > 0 {
            let (content, path) = (self.jobs.content.clone(), self.jobs.log_file(self.id));
            let store = blocking(move || content.put_file(&path));
            let stored = self.keeping(store).await?;
            self.kept(stored.map(Some))
        } else {
            None
        };
        // Finished chunks stay useful however the job ended.
        let mut all = std::mem::take(&mut self.progress.outputs);
        all.extend(outputs);
        let checkpoint = self.progress.checkpoint;
        all.extend(checkpoint.map(|hash| (CHECKPOINT.into(), hash)));
        let mut end = JobEnd {
            ending,
            outputs: all,
            log,
            log_lost: self.progress.log_lost.clone(),
            launches: self.progress.launches(),
            finished_chunks: self.progress.chunks,
            backend: self.backend.name().into(),
            place: self.place.clone(),
        };
        // The reason can quote the program, so only the kind is noted.
        let ending = serde_json::to_value(&end.ending)?;
        if let Err(reason) = self.write("job_finished", json!({ "ending": ending["kind"] })) {
            end.outputs.clear();
            end.ending = Ending::Failed { reason };
        }
        self.progress.end = Some(end);
        self.progress.waits_because = None;
        self.save()?;
        self.conclude().await
    }

    /// Cleans up and closes the job. This can be repeated.
    async fn conclude(mut self) -> Result<(), StoreError> {
        let backend = Arc::clone(&self.backend);
        if let Some(id) = self.launch_id() {
            while let Err(BackendError::Later(reason) | BackendError::Busy(reason)) =
                self.keeping(backend.clear(id)).await?
            {
                // It may still run, so the job stays open until this works.
                self.wait_because(Some(reason))?;
                self.keeping(sleep(backend.poll_every())).await?;
            }
        }
        self.wait_because(None)?;
        let end = serde_json::to_value(&self.progress.end)?;
        self.jobs.database.finish_job(&self.lease, &end)
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        if let Some(id) = self.launch_id() {
            self.backend.let_go(id);
        }
        // After a crash the claim runs out by itself. Otherwise the job would be back at once, and
        // crash again without a pause.
        if std::thread::panicking() {
            return;
        }
        // Does nothing if the job is over or someone else's.
        let _ = self.jobs.database.renew_job(&self.lease, Duration::ZERO);
    }
}

/// Whether a job may be started.
enum Permission {
    Given,
    Refused,
    Needed(Expense),
}

fn asked(backend: &dyn Backend, expense: Expense) -> Result<Value, StoreError> {
    let backend = backend.name().into();
    Ok(serde_json::to_value(Asked { backend, expense })?)
}

/// What the database calls the jobs of a backend. Those of a backend that is not set up wait.
fn kind(backend: &dyn Backend) -> String {
    format!("job:{}", backend.name())
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(since.unwrap_or_default().as_millis()).unwrap_or(u64::MAX)
}

fn at(path: &Path, source: io::Error) -> StoreError {
    let path = path.into();
    StoreError::Io { path, source }
}

/// Does something slow with files, on a thread of its own.
pub async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    let done = task::spawn_blocking(work).await;
    done.unwrap_or_else(|error| {
        Err(at(
            Path::new("a background thread"),
            io::Error::other(error),
        ))
    })
}
