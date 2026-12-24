//! Running jobs on this computer, in its sandboxes (FR-7.4).

use crate::{
    Backend, BackendError, BoxFuture, Environment, Finished, JobSpec, Launch, LaunchId, Look,
    Price, State, jobs::blocking,
};
use harness_sandbox::{Command, Ended, Fence, Recorder, Sandbox, Tier, Watcher};
use harness_store::{ContentHash, ContentStore, Id, StoreError, create_folder};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File, OpenOptions, Permissions, TryLockError},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};
use tokio::task::{self, JoinHandle};

/// Bytes kept of what a program writes.
const LONGEST_LOG: u64 = 16 << 20;

/// Bytes of the log that one look returns.
const PART: u64 = 1 << 20;

/// The most that one job may ask for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Most {
    /// Processors.
    pub cpus: u32,
    /// Bytes of memory.
    pub memory: u64,
    /// Bytes in each output.
    pub output: u64,
}

/// This computer. Each job runs in the sandbox that it needs, or not at all.
///
/// Its programs cannot go on without this process: the sandboxes see to that. So after a crash there
/// is nothing left to find, and the job is started again.
pub struct Local {
    /// The most that one job may ask for. The sandboxes have a limit for memory too.
    pub most: Most,
    root: PathBuf,
    home: PathBuf,
    content: ContentStore,
    sandboxes: Vec<Arc<dyn Sandbox>>,
    running: Mutex<HashMap<LaunchId, Running>>,
}

/// A launch that this process has started.
struct Running {
    task: JoinHandle<()>,
    state: Arc<Mutex<State>>,
    /// Held as long as the program could run, also by the task.
    _lock: Arc<Lock>,
}

impl Drop for Running {
    fn drop(&mut self) {
        // This drops the sandbox's future, which stops the program.
        self.task.abort();
    }
}

impl Local {
    /// Jobs get folders below `root`, which must be on a Linux disk and not in a private place such
    /// as `~/.rizy`. Each of the `sandboxes` is used for the jobs of its tier.
    #[must_use]
    pub fn new(
        root: &Path,
        home: &Path,
        content: ContentStore,
        sandboxes: Vec<Arc<dyn Sandbox>>,
    ) -> Self {
        let cpus = thread::available_parallelism().map_or(1, |all| all.get());
        Self {
            most: Most {
                cpus: u32::try_from(cpus).unwrap_or(u32::MAX),
                memory: 2 << 30,
                output: 8 << 30,
            },
            root: root.into(),
            home: home.into(),
            content,
            sandboxes,
            running: Mutex::default(),
        }
    }

    fn running(&self) -> MutexGuard<'_, HashMap<LaunchId, Running>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sandbox(&self, spec: &JobSpec) -> Option<&Arc<dyn Sandbox>> {
        let tier = Tier::of(&command(spec, Path::new("")));
        self.sandboxes.iter().find(|sandbox| sandbox.tier() == tier)
    }

    fn folder(&self, job: Id) -> PathBuf {
        self.root.join(job.to_string())
    }

    /// Makes sure that no other process runs this job. The lock ends with whoever holds it, however
    /// that happens.
    fn lock(&self, job: Id) -> Result<Lock, BackendError> {
        let folder = self.folder(job);
        // Waiting would not help, and nobody would see why nothing happens.
        let refused = |error: io::Error| {
            let folder = folder.display();
            BackendError::Refused(format!("its folder {folder} cannot be used: {error}"))
        };
        create_folder(&folder).map_err(refused)?;
        let path = folder.join("lock");
        let mut options = OpenOptions::new();
        let options = options.create(true).truncate(false).write(true);
        let file = options.open(&path).map_err(refused)?;
        match Lock::take(file, &path).map_err(refused)? {
            Some(lock) => Ok(lock),
            None => Err(BackendError::Later(
                "another process still runs this job, or has just cleaned up after it".into(),
            )),
        }
    }

    fn start(&self, launch: Launch) -> Result<(), BackendError> {
        let refused = |reason: &str| BackendError::Refused(reason.into());
        let sandbox = self.sandbox(&launch.spec).cloned();
        let sandbox = sandbox.ok_or_else(|| refused("its sandbox is not set up"))?;
        let mut running = self.running();
        if running.contains_key(&launch.id) {
            return Err(refused("it was started already"));
        }
        let lock = Arc::new(self.lock(launch.id.job)?);
        let state = Arc::new(Mutex::new(State::Running));
        let work = Work {
            sandbox,
            content: self.content.clone(),
            folder: self.folder(launch.id.job),
            home: self.home.clone(),
            most: self.most,
            launch: launch.clone(),
            lock: Arc::clone(&lock),
        };
        let ending = Arc::clone(&state);
        let task = task::spawn(async move {
            let finished = work.run().await;
            let finished = finished.unwrap_or_else(|reason| Finished::Failed { reason });
            *ending.lock().unwrap_or_else(PoisonError::into_inner) = State::Ended(finished);
        });
        let started = Running {
            task,
            state,
            _lock: lock,
        };
        running.insert(launch.id, started);
        Ok(())
    }

    fn see(&self, id: LaunchId, from: u64) -> Result<Look, BackendError> {
        let state = {
            let running = self.running();
            running.get(&id).map(|one| {
                let is_over = one.task.is_finished();
                let state = one.state.lock().unwrap_or_else(PoisonError::into_inner);
                match &*state {
                    State::Running if is_over => State::Ended(Finished::Failed {
                        reason: "Rizy itself crashed while running it".into(),
                    }),
                    state => state.clone(),
                }
            })
        };
        let Some(state) = state else {
            // Whoever started it may only be slow.
            self.lock(id.job)?;
            return Ok(Look {
                log: Vec::new(),
                state: State::Missing,
            });
        };
        let mut log = Vec::new();
        // There is none before the program starts.
        if let Ok(mut file) = File::open(log_file(&self.folder(id.job), id.number)) {
            let read = file.seek(SeekFrom::Start(from));
            let read = read.and_then(|_| file.take(PART).read_to_end(&mut log));
            read.map_err(|error| BackendError::Later(error.to_string()))?;
        }
        Ok(Look { log, state })
    }
}

impl Backend for Local {
    fn name(&self) -> &str {
        "local"
    }

    fn is_remote(&self) -> bool {
        false
    }

    fn poll_every(&self) -> Duration {
        Duration::from_millis(250)
    }

    fn accept(&self, spec: &JobSpec) -> Result<(), String> {
        match spec.environment {
            Environment::Installed => {}
            Environment::Image { .. } => {
                return Err("container images cannot be used on this computer".into());
            }
            Environment::LockFile { .. } => {
                return Err("lock files cannot be used on this computer".into());
            }
        }
        if spec.needs.gpu.is_some() {
            return Err("there is no sandbox for graphics cards on this computer".into());
        }
        if spec.needs.cpus > self.most.cpus {
            let most = self.most.cpus;
            return Err(format!("it may use at most {most} processors here"));
        }
        if spec.needs.memory > self.most.memory {
            let most = self.most.memory >> 20;
            return Err(format!("it may use at most {most} MB of memory here"));
        }
        let command = command(spec, Path::new(""));
        let sandbox = self.sandbox(spec).ok_or_else(|| {
            let tier = Tier::of(&command);
            format!("the {tier} sandbox is not set up")
        })?;
        if !sandbox.hosts(&command).is_empty() {
            return Err("jobs need a sandbox without network".into());
        }
        Ok(())
    }

    fn price<'a>(&'a self, _: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>> {
        Box::pin(async { Ok(Price::Free) })
    }

    fn place(&self, spec: &JobSpec) -> Value {
        let tier = Tier::of(&command(spec, Path::new(""))).as_str();
        let sandbox = self.sandbox(spec);
        let credentials = sandbox.map(|sandbox| sandbox.credentials());
        json!({ "sandbox_tier": tier, "credentials": credentials.unwrap_or_default() })
    }

    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async { self.start(launch) })
    }

    fn look(&self, id: LaunchId, from: u64) -> BoxFuture<'_, Result<Look, BackendError>> {
        Box::pin(async move { self.see(id, from) })
    }

    fn clear(&self, id: LaunchId) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            self.let_go(id);
            // Its task may still hold the lock for a moment. Without the lock nothing is deleted.
            let _lock = self.lock(id.job)?;
            let folder = self.folder(id.job);
            let removed = task::spawn_blocking(move || remove(&folder)).await;
            let removed = removed.unwrap_or_else(|error| Err(io::Error::other(error)));
            // The lock shows that nothing runs any more, so files that stay are only untidy.
            removed.map_err(|error| BackendError::Refused(error.to_string()))
        })
    }

    fn let_go(&self, id: LaunchId) {
        drop(self.running().remove(&id));
    }
}

/// The right to run a job. A program that is just being started has a copy of all open files for a
/// moment, so closing ours is not enough to give the right back.
pub struct Lock(pub File);

impl Lock {
    /// Takes the lock on the file at `path`, unless someone else has it.
    pub fn take(file: File, path: &Path) -> io::Result<Option<Self>> {
        match file.try_lock() {
            // Whoever had it before may have deleted the file. Then this lock protects nothing,
            // because others would lock a new one.
            Ok(()) => Ok(is_at(&file, path).then_some(Self(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Whether this is still the file at `path`.
fn is_at(file: &File, path: &Path) -> bool {
    let place = |found: io::Result<fs::Metadata>| found.map(|file| (file.dev(), file.ino())).ok();
    let own = place(file.metadata());
    own.is_some() && own == place(fs::metadata(path))
}

/// One launch, from its inputs to its outputs.
struct Work {
    sandbox: Arc<dyn Sandbox>,
    content: ContentStore,
    /// The job's.
    folder: PathBuf,
    home: PathBuf,
    most: Most,
    launch: Launch,
    lock: Arc<Lock>,
}

impl Work {
    async fn run(self) -> Result<Finished, String> {
        let number = self.launch.id.number;
        let own = self.folder.join(number.to_string());
        let said = |error: StoreError| error.to_string();
        {
            let (folder, own) = (self.folder.clone(), own.clone());
            let (content, spec) = (self.content.clone(), Arc::clone(&self.launch.spec));
            // A thread cannot be stopped. With the lock, nobody else starts until it is done.
            let lock = Arc::clone(&self.lock);
            let prepare = move || {
                let _lock = lock;
                prepare(&folder, &own, &content, &spec)
            };
            blocking(prepare).await.map_err(said)?;
        }
        let spec = &self.launch.spec;
        let watcher = follow(&log_file(&self.folder, number)).map_err(|error| error.to_string())?;
        let nothing: Recorder = Arc::new(|_| Err("jobs have no network".into()));
        let command = command(spec, &own);
        let ended = self.sandbox.run_watched(command, nothing, watcher).await;
        match ended.map_err(|error| error.to_string())? {
            Ended {
                timed_out: true, ..
            } => return Ok(Finished::TimedOut),
            Ended { code: 0, .. } => {}
            Ended { code, .. } => return Err(format!("the program ended with code {code}")),
        }
        let (content, spec) = (self.content.clone(), Arc::clone(spec));
        let (home, most, lock) = (self.home.clone(), self.most.output, self.lock);
        let collected = task::spawn_blocking(move || {
            let _lock = lock;
            collect(&own, &home, &content, &spec.outputs, most)
        });
        let outputs = collected.await.map_err(|error| error.to_string())??;
        Ok(Finished::Succeeded { outputs })
    }
}

fn log_file(folder: &Path, number: u32) -> PathBuf {
    folder.join(format!("{number}.log"))
}

/// What the sandbox is asked to run in the folder `own`.
fn command(spec: &JobSpec, own: &Path) -> Command {
    let mut env = spec.env.clone();
    env.insert("RIZY_CPUS".into(), spec.needs.cpus.to_string());
    Command {
        args: spec.args.clone(),
        env,
        folder: Some(own.into()),
        reads: vec![own.into()],
        writes: vec![own.join("out")],
        timeout: Some(spec.needs.time),
        memory: Some(spec.needs.memory),
        untrusted: spec.untrusted,
        gpu: spec.needs.gpu.is_some(),
        ..Command::new(&spec.program)
    }
}

/// Removes what earlier launches left and fills a new folder.
fn prepare(
    folder: &Path,
    own: &Path,
    content: &ContentStore,
    spec: &JobSpec,
) -> Result<(), StoreError> {
    let at = |path: &Path, source| StoreError::Io {
        path: path.into(),
        source,
    };
    for entry in fs::read_dir(folder).map_err(|error| at(folder, error))? {
        let entry = entry.map_err(|error| at(folder, error))?;
        if entry.file_name() != "lock" {
            let path = entry.path();
            remove(&path).map_err(|error| at(&path, error))?;
        }
    }
    for part in ["in", "out"] {
        let path = own.join(part);
        fs::create_dir_all(&path).map_err(|error| at(&path, error))?;
    }
    for (name, hash) in &spec.inputs {
        let path = own.join("in").join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| at(parent, error))?;
        }
        content.copy_to(*hash, &path)?;
    }
    Ok(())
}

/// Writes what the program writes to a file, up to a limit.
fn follow(path: &Path) -> io::Result<Watcher> {
    let log = Mutex::new((File::create_new(path)?, LONGEST_LOG, false));
    Ok(Arc::new(move |part: &[u8]| {
        let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
        let (file, room, is_cut) = &mut *log;
        let fits = usize::try_from(*room).unwrap_or(usize::MAX).min(part.len());
        // A full disk costs the log, not the job.
        let _ = file.write_all(&part[..fits]);
        *room -= fits as u64;
        if fits < part.len() && !*is_cut {
            *is_cut = true;
            let _ = file.write_all(b"\n[the rest of the log was left out]\n");
        }
    }))
}

/// Stores the outputs. The program chose what is in this folder, so nothing that leads out of it is
/// followed, and only ordinary files count.
fn collect(
    own: &Path,
    home: &Path,
    content: &ContentStore,
    names: &[String],
    most: u64,
) -> Result<BTreeMap<String, ContentHash>, String> {
    if names.is_empty() {
        return Ok(BTreeMap::new());
    }
    let fence = Fence::new(own, home).map_err(|error| error.to_string())?;
    let mut outputs = BTreeMap::new();
    for name in names {
        let failed = |error: String| format!("its output {name:?} cannot be used: {error}");
        let file = fence.open(&format!("out/{name}"));
        let file = file.map_err(|error| failed(error.to_string()))?;
        let hash = content.put_from(file, most);
        let hash = hash.map_err(|error| failed(error.to_string()))?;
        outputs.insert(name.clone(), hash);
    }
    Ok(outputs)
}

/// Deletes a file or folder, if it is there. Links are not followed. A program can take away the
/// right to look into its folders, so that is given back first if necessary.
fn remove(path: &Path) -> io::Result<()> {
    let try_it = || {
        let kind = fs::symlink_metadata(path)?.file_type();
        match kind.is_dir() {
            true => fs::remove_dir_all(path),
            false => fs::remove_file(path),
        }
    };
    let result = match try_it() {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            unlock(path)?;
            try_it()
        }
        result => result,
    };
    match result {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn unlock(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::set_permissions(path, Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            unlock(&entry?.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_ends_even_if_a_copy_of_its_file_is_still_open() {
        let folder = tempfile::tempdir().unwrap();
        let content = ContentStore::open(&folder.path().join("content")).unwrap();
        let local = Local::new(&folder.path().join("work"), folder.path(), content, vec![]);
        let job = Id::generate();
        let lock = local.lock(job).unwrap();
        let _copy = lock.0.try_clone().unwrap();
        assert!(local.lock(job).is_err());
        drop(lock);
        assert!(local.lock(job).is_ok());
    }

    /// One process opens the file, and before it can lock it another one cleans up.
    #[test]
    fn a_lock_on_a_deleted_file_does_not_count() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("lock");
        let take = |file| Lock::take(file, &path).unwrap();
        assert!(take(File::create(&path).unwrap()).is_some());
        let early = File::open(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(take(early.try_clone().unwrap()).is_none());
        let other = take(File::create(&path).unwrap());
        assert!(other.is_some());
        assert!(take(early).is_none(), "two have the right to run the job");
    }
}
