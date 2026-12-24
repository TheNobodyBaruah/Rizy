//! Running jobs on Google Colab, with its official command line program (FR-7.4).
//!
//! Free Colab is for exploration and teaching; a production campaign belongs on paid compute. Its
//! computers can disappear at any time, so jobs for it should have chunks.
//!
//! Each launch gets a computer of its own. There, `worker.py` runs the job and leaves its status, log
//! and outputs in files, and Rizy fetches those. `cut.py` takes the network and all rights from the
//! program first. See `docs/adr/0010-colab.md`.

mod cli;

use crate::{
    Backend, BackendError, BoxFuture, Environment, Finished, JobSpec, Launch, LaunchId, Look,
    Price, State, local::Lock,
};
use aws_lc_rs::digest::{SHA256, digest};
use cli::{Cli, Trouble};
use harness_store::{ContentHash, ContentStore, Id, create_folder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;

const WORKER: &str = include_str!("worker.py");
const CUT: &str = include_str!("cut.py");

/// Graphics cards that Colab has.
const CARDS: [&str; 5] = ["T4", "L4", "G4", "H100", "A100"];

/// The most that the usual computers of Colab have.
const MOST_CPUS: u32 = 2;
const MOST_MEMORY: u64 = 12 << 30;

/// No free computer lives longer.
const MOST_TIME: Duration = Duration::from_secs(12 * 60 * 60);

/// The most bytes of all inputs together, and of each output. About 0.8 MB per second get through.
const MOST_INPUT: u64 = 256 << 20;
const MOST_OUTPUT: u64 = 256 << 20;

/// Files are sent and fetched in parts of this size, so many at the same time. Larger ones got stuck.
const PART: usize = 2 << 20;
const AT_ONCE: usize = 4;

/// The size of the parts of the log, the same as in the worker.
const LOG_PART: u64 = 256 << 10;

/// How often a transfer is tried.
const TRIES: u32 = 3;

/// How often Colab is asked for a new computer that it does not list, and the pause in between.
const LISTINGS: u32 = 6;
const LISTED: Duration = Duration::from_secs(3);

/// How long the worker may take to begin.
const BEGIN: Duration = Duration::from_secs(120);

/// How long a computer waits with its results for Rizy, in seconds. Then it gives itself back.
const LINGER: u32 = 60 * 60;

/// Google Colab.
pub struct Colab {
    /// How often to look at a job. Each look takes about three seconds and a few requests.
    pub poll: Duration,
    /// How long a worker may be silent before its computer is given back.
    pub silence: Duration,
    /// Whether it takes programs that could be hostile, such as all that a model submits. There they
    /// have a computer to themselves, but on it only a filter and a user without rights keep them from
    /// the internet. That is weaker than a virtual machine on this computer, so the user has to decide.
    pub takes_untrusted: bool,
    /// Whether it takes data that is proprietary or that nobody has classified. The user has allowed that
    /// for now. Google can then see it.
    pub takes_private: bool,
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    content: ContentStore,
    cli: Cli,
}

/// How far a launch is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// A computer is being asked for or filled. If nobody works on that any more, it is given back.
    Making,
    /// Its worker has begun.
    Running,
    /// It has no computer any more.
    Gone,
}

/// What is remembered of the latest launch of a job. It stays when the job is over, so that an old
/// launch is recognised.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Record {
    number: u32,
    phase: Phase,
    /// Colab's own name of the computer, once it is known.
    endpoint: Option<String>,
    /// What the user should know if the launch is lost.
    note: Option<String>,
    /// What the worker last counted, and when that was new, in milliseconds since 1970.
    #[serde(default)]
    beat: (u64, u64),
    /// How it ended and how long its log was, once all of that is here.
    end: Option<(End, u64)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum End {
    Succeeded {
        outputs: BTreeMap<String, ContentHash>,
    },
    Failed {
        reason: String,
    },
    TimedOut,
}

/// What the worker says.
#[derive(Deserialize)]
struct Told {
    /// The length of the log.
    log: u64,
    /// It counts as long as it lives.
    beat: u64,
    ending: Option<Ending>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Ending {
    Succeeded { outputs: Vec<Output> },
    Failed { reason: String },
    TimedOut,
}

#[derive(Deserialize)]
struct Output {
    name: String,
    /// The SHA-256 of each part.
    parts: Vec<String>,
}

/// One of the user's computers at Colab.
struct Computer {
    /// `None` if this job did not start it, as far as is known.
    name: Option<String>,
    endpoint: String,
    hardware: String,
}

impl Colab {
    /// Uses the `colab` program at this path. What it knows about each job is kept below `root`.
    /// The user must have signed in with that program.
    #[must_use]
    pub fn new(root: &Path, program: &Path, content: ContentStore) -> Self {
        let inner = Inner {
            root: root.into(),
            content,
            cli: Cli::new(program),
        };
        Self {
            poll: Duration::from_secs(15),
            silence: Duration::from_secs(5 * 60),
            takes_untrusted: false,
            takes_private: true,
            inner: Arc::new(inner),
        }
    }

    /// Does something slow on a thread of its own. If nobody waits for it any more, it goes on, and
    /// its lock keeps others out. Rizy can be closed nevertheless.
    fn aside<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Inner) -> Result<T, BackendError> + Send + 'static,
    ) -> BoxFuture<'_, Result<T, BackendError>> {
        let (send, receive) = oneshot::channel();
        let inner = Arc::clone(&self.inner);
        let started = thread::Builder::new().spawn(move || {
            let _ = send.send(work(&inner));
        });
        Box::pin(async move {
            started.map_err(|error| BackendError::Later(error.to_string()))?;
            let crashed = |_| BackendError::Later("Rizy itself crashed while asking Colab".into());
            receive.await.map_err(crashed)?
        })
    }
}

impl Backend for Colab {
    fn name(&self) -> &str {
        "colab"
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn takes_private(&self) -> bool {
        self.takes_private
    }

    fn poll_every(&self) -> Duration {
        self.poll
    }

    fn accept(&self, spec: &JobSpec) -> Result<(), String> {
        match spec.environment {
            Environment::Installed => {}
            Environment::Image { .. } => return Err("Colab runs no container images".into()),
            Environment::LockFile { .. } => return Err("Colab cannot use lock files yet".into()),
        }
        if spec.untrusted && !self.takes_untrusted {
            return Err(
                "what a model submits is untrusted, and the settings do not allow that on Colab"
                    .into(),
            );
        }
        if let Some(card) = &spec.needs.gpu
            && !CARDS.contains(&card.as_str())
        {
            let cards = CARDS.join(", ");
            return Err(format!("Colab has no graphics card {card:?}, only {cards}"));
        }
        if spec.needs.cpus > MOST_CPUS {
            return Err(format!(
                "it may use at most {MOST_CPUS} processors on Colab"
            ));
        }
        if spec.needs.memory > MOST_MEMORY {
            let most = MOST_MEMORY >> 20;
            return Err(format!("it may use at most {most} MB of memory on Colab"));
        }
        if spec.needs.time > MOST_TIME {
            return Err("a computer of Colab lives 12 hours at most. Use chunks".into());
        }
        self.inner.inputs_fit(spec)
    }

    fn price<'a>(&'a self, _: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>> {
        self.aside(|inner| inner.price())
    }

    fn place(&self, spec: &JobSpec) -> Value {
        // What has left this computer should be easy to find.
        json!({ "sandbox_tier": "colab", "credentials": [], "data_class": spec.data_class })
    }

    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>> {
        let pause = self.poll.min(LISTED);
        self.aside(move |inner| {
            let desk = inner.desk(launch.id.job)?;
            desk.launch(launch.id.number, &launch.spec, pause)
        })
    }

    fn look(&self, id: LaunchId, from: u64) -> BoxFuture<'_, Result<Look, BackendError>> {
        let silence = self.silence;
        // Nothing that goes wrong here says anything about the job.
        self.aside(move |inner| {
            let look = inner
                .desk(id.job)
                .and_then(|desk| desk.look(id.number, from, silence));
            look.map_err(on_hold)
        })
    }

    fn clear(&self, id: LaunchId) -> BoxFuture<'_, Result<(), BackendError>> {
        self.aside(move |inner| {
            let desk = inner.desk(id.job).map_err(on_hold)?;
            // Until then it may still run, whatever went wrong.
            desk.stop(id.number).map_err(on_hold)?;
            desk.tidy(id.number).map_err(refused)
        })
    }

    /// It goes on without us.
    fn let_go(&self, _: LaunchId) {}
}

impl Inner {
    fn inputs_fit(&self, spec: &JobSpec) -> Result<(), String> {
        let mut all = 0_u64;
        for hash in spec.inputs.values() {
            // Whether it is there is checked elsewhere.
            let file = self.content.file(*hash).ok();
            let size = file.and_then(|file| fs::metadata(file).ok());
            all = all.saturating_add(size.map_or(0, |file| file.len()));
        }
        if all > MOST_INPUT {
            let (all, most) = (all >> 20, MOST_INPUT >> 20);
            return Err(format!(
                "its inputs have {all} MB, and at most {most} MB fit through to Colab"
            ));
        }
        Ok(())
    }

    fn price(&self) -> Result<Price, BackendError> {
        create_folder(&self.root).map_err(refused)?;
        let asks = self.root.join("price");
        create_folder(&asks).map_err(refused)?;
        let said = self.cli.run(&asks, None, &["usage"]);
        let said = said.map_err(|trouble| match trouble {
            Trouble::Never(reason) => BackendError::Refused(reason),
            trouble => trouble.into(),
        })?;
        let balance = said.lines().find_map(|line| {
            let line = line.strip_prefix("Current balance: ")?;
            line.strip_suffix(" compute units")
        });
        // Whoever has paid units may use them up, and how fast is nowhere to be read beforehand.
        Ok(match balance {
            Some("0.00") => Price::Free,
            _ => Price::Unknown,
        })
    }

    /// The right to work on a job, and the folder for that.
    fn desk(&self, job: Id) -> Result<Desk<'_>, BackendError> {
        create_folder(&self.root).map_err(refused)?;
        let folder = self.root.join(job.to_string());
        create_folder(&folder).map_err(refused)?;
        let path = folder.join("lock");
        let mut options = OpenOptions::new();
        let options = options.create(true).truncate(false).read(true).write(true);
        let file = options.open(&path).map_err(refused)?;
        let lock = Lock::take(file, &path).map_err(refused)?;
        let lock =
            lock.ok_or_else(|| later("Rizy is still busy with it, maybe in another window"))?;
        Ok(Desk {
            inner: self,
            // Not longer than names can be, and different for each job.
            name: format!("rizy-{job}"),
            folder,
            lock,
        })
    }

    /// The computers that belong to jobs.
    fn known(&self) -> HashSet<String> {
        let folders = fs::read_dir(&self.root).into_iter().flatten().flatten();
        let records = folders.filter_map(|folder| read_record(&folder.path()).ok()?);
        records.filter_map(|record| record.endpoint).collect()
    }
}

/// Works on one job. Nobody else does in the meantime.
struct Desk<'a> {
    inner: &'a Inner,
    folder: PathBuf,
    name: String,
    lock: Lock,
}

impl Desk<'_> {
    fn colab(&self, args: &[&str]) -> Result<String, Trouble> {
        self.inner.cli.run(&self.folder, Some(&self.lock.0), args)
    }

    fn record(&self) -> Result<Option<Record>, BackendError> {
        read_record(&self.folder).map_err(refused)
    }

    fn save(&self, record: &Record) -> Result<(), BackendError> {
        let write = || {
            let new = self.folder.join("record.new");
            let mut file = File::create(&new)?;
            file.write_all(&serde_json::to_vec(record)?)?;
            file.sync_all()?;
            fs::rename(new, self.folder.join("record"))
        };
        write().map_err(|error: io::Error| later(format!("it cannot be written down: {error}")))
    }

    fn launch(&self, number: u32, spec: &JobSpec, pause: Duration) -> Result<(), BackendError> {
        if let Some(mut old) = self.record()? {
            if number <= old.number {
                return Err(BackendError::Refused("a newer launch is known".into()));
            }
            self.give_back(&mut old)?;
        }
        self.inner.inputs_fit(spec).map_err(BackendError::Refused)?;
        // First, as this can fail without any computer.
        let files = self.pack(spec)?;
        let mut record = Record {
            number,
            phase: Phase::Making,
            endpoint: None,
            note: None,
            beat: (0, 0),
            end: None,
        };
        self.save(&record)?;
        let mut ask = vec!["new", "-s", &self.name];
        if let Some(card) = &spec.needs.gpu {
            ask.extend(["--gpu", card]);
        }
        if let Err(trouble) = self.colab(&ask) {
            let Some((reason, is_certain)) = trouble.is_full(spec.needs.gpu.as_deref()) else {
                // The next look finds out whether there is one.
                return Err(trouble.into());
            };
            if !is_certain {
                self.give_back(&mut record)?;
            }
            record.phase = Phase::Gone;
            self.save(&record)?;
            return Err(BackendError::Busy(reason));
        }
        // At once: from now on somebody knows which one it is.
        let session = self.session();
        record.endpoint = session.as_ref().and_then(|text| endpoint(text, &self.name));
        self.save(&record)?;
        let Some(own) = self.await_listing(session.as_deref(), pause)? else {
            // This needs no list.
            self.colab(&["stop", "-s", &self.name])?;
            return Err(later(
                "Colab did not list the computer that it had just started",
            ));
        };
        record.endpoint = Some(own.endpoint);
        self.save(&record)?;
        let wanted = spec.needs.gpu.as_deref().unwrap_or("CPU");
        if own.hardware != wanted {
            self.give_back(&mut record)?;
            let given = own.hardware;
            return Err(BackendError::Refused(format!(
                "Colab gave a computer with {given} instead of {wanted}, so it was not used"
            )));
        }
        // From here on, a failure is one of this computer. It counts, so this is not tried forever.
        if let Err(trouble) = self.begin(&files) {
            let note = format!("[Rizy: a computer of Colab could not be used: {trouble}]\n");
            record.note = Some(note);
            self.save(&record)?;
            // If this does not work now, the next look does it.
            let _ = self.give_back(&mut record);
            return Ok(());
        }
        record.phase = Phase::Running;
        record.beat.1 = now();
        self.save(&record)
    }

    /// What the `colab` program remembers of its computer.
    fn session(&self) -> Option<Vec<u8>> {
        fs::read(self.folder.join("sessions.json")).ok()
    }

    /// Finds the new computer in Colab's list. The program forgets computers that are not on it,
    /// even if they are only too new, so it is reminded.
    fn await_listing(
        &self,
        session: Option<&[u8]>,
        pause: Duration,
    ) -> Result<Option<Computer>, BackendError> {
        for _ in 0..LISTINGS {
            let found = self.computers();
            let found = found?.into_iter().find(|one| one.is(&self.name));
            if found.is_some() {
                return Ok(found);
            }
            if let Some(session) = session {
                fs::write(self.folder.join("sessions.json"), session).map_err(later)?;
            }
            thread::sleep(pause);
        }
        Ok(None)
    }

    /// Puts all that a job needs into files that can be sent. Returns them with their places.
    fn pack(&self, spec: &JobSpec) -> Result<Vec<(PathBuf, String)>, BackendError> {
        let folder = self.folder.join("send");
        empty(&folder).map_err(refused)?;
        let mut files = Vec::new();
        let mut add = |place: String, content: &[u8]| {
            let path = folder.join(files.len().to_string());
            fs::write(&path, content)?;
            files.push((path, place));
            io::Result::Ok(())
        };
        let mut inputs = Vec::new();
        for (number, (name, hash)) in spec.inputs.iter().enumerate() {
            // This checks it.
            let content = self.inner.content.get(*hash);
            let content = content.map_err(refused)?;
            let mut parts = 0;
            for part in content.chunks(PART) {
                add(format!("/content/rizy-in.{number}.{parts}"), part).map_err(refused)?;
                parts += 1;
            }
            inputs.push(json!({ "name": name, "parts": parts, "sha256": sha256(&content) }));
        }
        let mut env = spec.env.clone();
        env.insert("RIZY_CPUS".into(), spec.needs.cpus.to_string());
        let run = json!({
            "program": spec.program,
            "args": spec.args,
            "env": env,
            "inputs": inputs,
            "outputs": spec.outputs,
            "seconds": spec.needs.time.as_secs_f64(),
            "memory": spec.needs.memory,
            "most_output": MOST_OUTPUT,
            "part": PART,
            "linger": LINGER,
            "card": spec.needs.gpu.is_some(),
        });
        add("/content/rizy-run".into(), run.to_string().as_bytes()).map_err(refused)?;
        add("/content/rizy-cut.py".into(), CUT.as_bytes()).map_err(refused)?;
        Ok(files)
    }

    /// Sends the files and starts the worker.
    fn begin(&self, files: &[(PathBuf, String)]) -> Result<(), Trouble> {
        side_by_side(files, |(path, place)| {
            let path = path.to_string_lossy();
            again(|| self.colab(&["upload", "-s", &self.name, &path, place]))
        })?;
        let _ = fs::remove_dir_all(self.folder.join("send"));
        let worker = self.folder.join("worker.py");
        fs::write(&worker, WORKER)?;
        let worker = worker.to_string_lossy();
        let args = ["exec", "-s", &self.name, "--timeout", "0", "-f", &worker];
        // This program would only end with the job. The worker goes on without it.
        let mut started = self.inner.cli.start(&self.folder, None, &args)?;
        let until = Instant::now() + BEGIN;
        loop {
            // It must not wait for the first look, or an end of this program would go unseen.
            let over = started.over()?;
            if self.fetch("status").is_ok() {
                return Ok(());
            }
            if let Some(said) = over {
                said?;
                return Err(Trouble::said("its worker ended at once"));
            }
            if Instant::now() > until {
                return Err(Trouble::said("its worker did not begin"));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Reads a file of the worker.
    fn fetch(&self, name: &str) -> Result<Vec<u8>, Trouble> {
        let path = self.folder.join(format!("got.{name}"));
        let place = format!("/content/rizy/{name}");
        let to = path.to_string_lossy();
        self.colab(&["download", "-s", &self.name, &place, &to])?;
        let content = fs::read(&path)?;
        let _ = fs::remove_file(path);
        Ok(content)
    }

    fn look(&self, number: u32, from: u64, silence: Duration) -> Result<Look, BackendError> {
        let record = self.record()?.filter(|record| record.number == number);
        let Some(mut record) = record else {
            return Ok(Look {
                log: Vec::new(),
                state: State::Missing,
            });
        };
        match record.phase {
            Phase::Running => {}
            // Whoever began this would still have the lock.
            Phase::Gone | Phase::Making => {
                self.give_back(&mut record)?;
                return self.missing(&mut record);
            }
        }
        if let Some((end, log)) = &record.end
            && from >= *log
        {
            return Ok(Look {
                log: Vec::new(),
                state: State::Ended(end.clone().into()),
            });
        }
        let told = match self.fetch("status") {
            Ok(told) => told,
            Err(trouble) => {
                let computers = self.computers()?;
                return match computers.iter().find(|one| record.is(one)) {
                    Some(own) if own.is(&self.name) => Err(trouble.into()),
                    // Without its name, no command can reach it any more.
                    Some(_) => self.lose(&mut record, "a computer of Colab lost its name"),
                    None => self.lose(&mut record, "Colab took its computer back"),
                };
            }
        };
        let told: Told = serde_json::from_slice(&told)
            .map_err(|_| later("what its worker says cannot be read"))?;
        if told.beat != record.beat.0 {
            record.beat = (told.beat, now());
            self.save(&record)?;
        } else if told.ending.is_none()
            && u128::from(now().saturating_sub(record.beat.1)) > silence.as_millis()
        {
            return self.lose(&mut record, "its worker on Colab stopped answering");
        }
        let log = self.log(from, told.log)?;
        let state = match told.ending {
            None => State::Running,
            Some(ending) => {
                let end = self.end(ending)?;
                record.end = Some((end.clone(), told.log));
                self.save(&record)?;
                State::Ended(end.into())
            }
        };
        Ok(Look { log, state })
    }

    /// Gives up a launch that cannot be saved.
    fn lose(&self, record: &mut Record, why: &str) -> Result<Look, BackendError> {
        record.note = Some(format!("[Rizy: {why}]\n"));
        self.give_back(record)?;
        self.missing(record)
    }

    /// Says once what the user should know about a launch that is lost.
    fn missing(&self, record: &mut Record) -> Result<Look, BackendError> {
        let note = record.note.take();
        if note.is_some() {
            self.save(record)?;
        }
        Ok(Look {
            log: note.unwrap_or_default().into(),
            state: State::Missing,
        })
    }

    /// The log between these places.
    fn log(&self, from: u64, to: u64) -> Result<Vec<u8>, BackendError> {
        if from >= to {
            return Ok(Vec::new());
        }
        let first = from / LOG_PART;
        let parts: Vec<u64> = (first..to.div_ceil(LOG_PART)).collect();
        let parts = side_by_side(&parts, |part| again(|| self.fetch(&format!("log.{part}"))))?;
        // There can be more by now, which belongs to the next look.
        let parts = parts.concat();
        let cut = |place: u64| usize::try_from(place - first * LOG_PART).unwrap_or(usize::MAX);
        let part = parts.get(cut(from)..cut(to));
        Ok(part
            .ok_or_else(|| later("a part of its log is missing"))?
            .to_vec())
    }

    /// Fetches the outputs into the store.
    fn end(&self, ending: Ending) -> Result<End, BackendError> {
        let found = match ending {
            Ending::Succeeded { outputs } => outputs,
            Ending::Failed { reason } => return Ok(End::Failed { reason }),
            Ending::TimedOut => return Ok(End::TimedOut),
        };
        let folder = self.folder.join("get");
        // Whatever is there already is checked again.
        create_folder(&folder).map_err(refused)?;
        let mut parts = Vec::new();
        for (number, output) in found.iter().enumerate() {
            let own = output.parts.iter().enumerate();
            parts.extend(own.map(|(part, hash)| (format!("out.{number}.{part}"), hash)));
        }
        side_by_side(&parts, |(name, hash)| {
            let path = folder.join(name);
            if fs::read(&path).is_ok_and(|content| sha256(&content) == **hash) {
                return Ok(());
            }
            again(|| {
                let content = self.fetch(name)?;
                if sha256(&content) != **hash {
                    return Err(Trouble::said("a result was damaged on the way"));
                }
                Ok(fs::write(&path, content)?)
            })
        })?;
        let mut outputs = BTreeMap::new();
        for (number, output) in found.into_iter().enumerate() {
            let mut whole: Box<dyn Read> = Box::new(io::empty());
            for part in 0..output.parts.len() {
                let part = File::open(folder.join(format!("out.{number}.{part}")));
                whole = Box::new(whole.chain(part.map_err(later)?));
            }
            let stored = self.inner.content.put_from(whole, MOST_OUTPUT);
            outputs.insert(output.name, stored.map_err(later)?);
        }
        let _ = fs::remove_dir_all(folder);
        Ok(End::Succeeded { outputs })
    }

    /// Stops this launch, but not a newer one.
    fn stop(&self, number: u32) -> Result<(), BackendError> {
        match self.record()? {
            Some(mut record) if record.number <= number => self.give_back(&mut record),
            _ => Ok(()),
        }
    }

    /// Deletes what is left of it, except for its number.
    fn tidy(&self, number: u32) -> io::Result<()> {
        if read_record(&self.folder)?.is_some_and(|record| record.number > number) {
            return Ok(());
        }
        for entry in fs::read_dir(&self.folder)?.flatten() {
            if !matches!(entry.file_name().to_str(), Some("record" | "lock")) {
                let path = entry.path();
                let removed = match path.is_dir() {
                    true => fs::remove_dir_all(path),
                    false => fs::remove_file(path),
                };
                removed?;
            }
        }
        Ok(())
    }

    /// Makes sure that the launch has no computer any more.
    fn give_back(&self, record: &mut Record) -> Result<(), BackendError> {
        if record.phase == Phase::Gone {
            return Ok(());
        }
        let computers = self.computers()?;
        let own = |one: &Computer| record.is(one) || one.is(&self.name);
        if let Some(found) = computers.iter().find(|one| own(one)) {
            // By this name, because it is the only one that cannot mean another computer.
            let stopped = self.colab(&["stop", "-s", &found.endpoint]);
            if self.computers()?.iter().any(own) {
                stopped?;
                return Err(later("Colab has not stopped its computer yet"));
            }
        } else if record.endpoint.is_none() {
            // It was asked for, and nobody saw the answer. It would have no name then.
            let known = self.inner.known();
            let is_strange = |one: &&Computer| one.name.is_none() && !known.contains(&one.endpoint);
            if computers.iter().any(|one| is_strange(&one)) {
                record.note = Some(
                    "[Rizy: the start of a computer was interrupted, and Colab lists one that Rizy \
                     cannot recognise. It may be a notebook of yours, so it was not stopped. Please \
                     look with `colab sessions`, and stop it with `colab stop -s` if it is not]\n"
                        .into(),
                );
            }
        }
        record.phase = Phase::Gone;
        self.save(record)
    }

    /// All computers of the user. An answer that is not understood is never taken for "none".
    fn computers(&self) -> Result<Vec<Computer>, BackendError> {
        let said = self.colab(&["sessions"])?;
        let found: Vec<_> = said.lines().filter_map(Computer::read).collect();
        if found.is_empty() && !said.contains("No active sessions found on server") {
            return Err(later("Colab does not say which computers there are"));
        }
        Ok(found)
    }
}

impl Computer {
    fn read(line: &str) -> Option<Self> {
        let (name, rest) = line.strip_prefix('[')?.split_once("] ")?;
        let (endpoint, rest) = rest.split_once(" | Hardware: ")?;
        Some(Self {
            name: (name != "?").then(|| name.into()),
            endpoint: endpoint.into(),
            hardware: rest.split(" | ").next()?.into(),
        })
    }

    fn is(&self, name: &str) -> bool {
        self.name.as_deref() == Some(name)
    }
}

impl Record {
    fn is(&self, computer: &Computer) -> bool {
        self.endpoint.as_ref() == Some(&computer.endpoint)
    }
}

impl From<End> for Finished {
    fn from(end: End) -> Self {
        match end {
            End::Succeeded { outputs } => Self::Succeeded { outputs },
            End::Failed { reason } => Self::Failed { reason },
            End::TimedOut => Self::TimedOut,
        }
    }
}

/// The program keeps a key beside it, so nothing else is read.
fn endpoint(session: &[u8], name: &str) -> Option<String> {
    let sessions: Value = serde_json::from_slice(session).ok()?;
    Some(sessions.get(name)?.get("endpoint")?.as_str()?.into())
}

fn read_record(folder: &Path) -> io::Result<Option<Record>> {
    match fs::read(folder.join("record")) {
        Ok(text) => Ok(Some(serde_json::from_slice(&text)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn refused(error: impl ToString) -> BackendError {
    BackendError::Refused(error.to_string())
}

fn later(reason: impl ToString) -> BackendError {
    BackendError::Later(reason.to_string())
}

/// Whatever went wrong, it is tried again.
fn on_hold(error: BackendError) -> BackendError {
    let (BackendError::Refused(reason) | BackendError::Later(reason) | BackendError::Busy(reason)) =
        error;
    BackendError::Later(reason)
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    u64::try_from(since.unwrap_or_default().as_millis()).unwrap_or(u64::MAX)
}

fn sha256(content: &[u8]) -> String {
    let hash = digest(&SHA256, content);
    hash.as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// An empty folder that only the user can read.
fn empty(folder: &Path) -> io::Result<()> {
    match fs::remove_dir_all(folder) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    create_folder(folder)
}

fn again<T>(mut work: impl FnMut() -> Result<T, Trouble>) -> Result<T, Trouble> {
    let mut result = work();
    for _ in 1..TRIES {
        if result.is_ok() {
            break;
        }
        result = work();
    }
    result
}

/// Does this for all of them, a few at a time. The results are in the same order.
fn side_by_side<T: Sync, R: Send>(
    all: &[T],
    work: impl Fn(&T) -> Result<R, Trouble> + Sync,
) -> Result<Vec<R>, Trouble> {
    let mut results = Vec::new();
    for group in all.chunks(AT_ONCE) {
        let done: Vec<_> = thread::scope(|scope| {
            let threads: Vec<_> = group.iter().map(|one| scope.spawn(|| work(one))).collect();
            threads
                .into_iter()
                .map(thread::ScopedJoinHandle::join)
                .collect()
        });
        for one in done {
            results.push(one.map_err(|_| Trouble::said("Rizy itself crashed"))??);
        }
    }
    Ok(results)
}
