//! Real programs for tests: without protection on this computer, and in a service far away that only
//! pretends to be far away. It has files and programs of its own, and takes computers back.

use super::{BoxFuture, Watcher};
use harness_compute::{
    Backend, BackendError, Finished, JobSpec, Launch, LaunchId, Look, Price, State,
};
use harness_sandbox::{Command, Ended, Recorder, Sandbox, SandboxError, Tier};
use harness_store::{ContentHash, ContentStore, Id};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::Path,
    process::{Child, Stdio},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::TempDir;
use tokio::time::sleep;

/// A program with its children. Dropping it stops them.
struct Program {
    child: Child,
    /// Where its output goes.
    log: TempDir,
    until: Instant,
}

impl Program {
    fn start(
        program: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        folder: &Path,
        time: Duration,
    ) -> Self {
        let log = tempfile::tempdir().unwrap();
        let file = File::create(log.path().join("log")).unwrap();
        let mut process = std::process::Command::new(program);
        process.args(args).envs(env).current_dir(folder);
        process.stdin(Stdio::null()).stderr(Stdio::null());
        let child = process.stdout(file).process_group(0).spawn().unwrap();
        let until = Instant::now() + time;
        Self { child, log, until }
    }

    fn log(&self) -> Vec<u8> {
        fs::read(self.log.path().join("log")).unwrap()
    }

    /// How it ended, or that its time is up.
    fn end(&mut self) -> Option<Result<i32, ()>> {
        if let Some(status) = self.child.try_wait().unwrap() {
            let code = status.code();
            return Some(Ok(code.unwrap_or_else(|| 128 + status.signal().unwrap())));
        }
        (Instant::now() >= self.until).then(|| {
            self.stop();
            Err(())
        })
    }

    fn stop(&mut self) {
        if self.child.try_wait().unwrap().is_none() {
            let group = format!("-{}", self.child.id());
            let mut kill = std::process::Command::new("kill");
            kill.args(["-9", "--", &group]).status().unwrap();
            self.child.wait().unwrap();
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Runs programs without any protection, so that jobs can be tested where bubblewrap cannot work.
pub struct Open;

impl Sandbox for Open {
    fn tier(&self) -> Tier {
        Tier::Process
    }

    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn hosts(&self, _: &Command) -> Vec<String> {
        Vec::new()
    }

    fn run_watched(
        &self,
        command: Command,
        _: Recorder,
        watcher: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        Box::pin(async move {
            let folder = command.folder.unwrap();
            let time = command.timeout.unwrap();
            let (program, env) = (&command.program, &command.env);
            let mut program = Program::start(program, &command.args, env, &folder, time);
            let mut seen = 0;
            loop {
                let end = program.end();
                let log = program.log();
                watcher(&log[seen..]);
                seen = log.len();
                if let Some(end) = end {
                    return Ok(Ended {
                        code: end.unwrap_or(137),
                        timed_out: end.is_err(),
                        ..Ended::default()
                    });
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
    }
}

/// One launch in the service.
struct Rented {
    folder: TempDir,
    spec: JobSpec,
    program: Program,
    state: State,
}

/// The service. It goes on when nobody watches.
pub struct Cloud {
    /// The store of whoever submits. The service only touches it to fetch and to deliver.
    pub content: ContentStore,
    /// Launches by number whose computer is taken back before their results are delivered.
    pub reclaims: fn(u32) -> bool,
    /// What each launch costs at most.
    pub price: Mutex<Price>,
    /// Launches by number that fail without a clear reason.
    pub breaks: fn(u32) -> bool,
    /// When something was asked of it.
    pub asked: Mutex<Vec<Instant>>,
    /// How many more times it has no computer to give.
    pub is_full: AtomicU32,
    /// While this is set, nothing can be deleted.
    pub is_stuck: AtomicBool,
    /// What each launch had to fetch.
    pub fetched: Mutex<Vec<(LaunchId, BTreeMap<String, ContentHash>)>>,
    rented: Mutex<HashMap<LaunchId, Rented>>,
    newest: Mutex<HashMap<Id, u32>>,
}

impl Cloud {
    pub fn new(content: ContentStore) -> Self {
        Self {
            content,
            reclaims: |_| false,
            price: Mutex::new(Price::Free),
            breaks: |_| false,
            asked: Mutex::default(),
            is_full: AtomicU32::new(0),
            is_stuck: AtomicBool::new(false),
            fetched: Mutex::default(),
            rented: Mutex::default(),
            newest: Mutex::default(),
        }
    }

    /// Whether nothing is rented.
    pub fn is_empty(&self) -> bool {
        self.rented.lock().unwrap().is_empty()
    }

    fn start(&self, launch: &Launch) -> Result<(), BackendError> {
        let refused = |reason: String| BackendError::Refused(reason);
        let mut newest = self.newest.lock().unwrap();
        let newest = newest.entry(launch.id.job).or_default();
        if launch.id.number <= *newest {
            return Err(refused("a newer launch is known".into()));
        }
        *newest = launch.id.number;
        self.asked.lock().unwrap().push(Instant::now());
        if (self.breaks)(launch.id.number) {
            return Err(BackendError::Later("something odd".into()));
        }
        let left = self.is_full.load(Ordering::SeqCst);
        if left > 0 {
            self.is_full.store(left - 1, Ordering::SeqCst);
            return Err(BackendError::Busy("all computers are taken".into()));
        }
        let folder = tempfile::tempdir().unwrap();
        for part in ["in", "out"] {
            fs::create_dir(folder.path().join(part)).unwrap();
        }
        let spec = &launch.spec;
        for (name, hash) in &spec.inputs {
            let content = self.content.get(*hash);
            let content = content.map_err(|error| refused(error.to_string()))?;
            fs::write(folder.path().join("in").join(name), content).unwrap();
        }
        let fetched = (launch.id, spec.inputs.clone());
        self.fetched.lock().unwrap().push(fetched);
        let (env, time) = (&spec.env, spec.needs.time);
        let program = Program::start(&spec.program, &spec.args, env, folder.path(), time);
        let rented = Rented {
            folder,
            spec: (**spec).clone(),
            program,
            state: State::Running,
        };
        self.rented.lock().unwrap().insert(launch.id, rented);
        Ok(())
    }

    fn see(&self, id: LaunchId, from: u64) -> Look {
        let mut rented = self.rented.lock().unwrap();
        let Some(one) = rented.get_mut(&id) else {
            return Look {
                log: Vec::new(),
                state: State::Missing,
            };
        };
        if one.state == State::Running
            && let Some(end) = one.program.end()
        {
            one.state = State::Ended(self.deliver(one.folder.path(), &one.spec, end));
        }
        let log = one.program.log();
        let from = usize::try_from(from).unwrap().min(log.len());
        let look = Look {
            log: log[from..].to_vec(),
            state: one.state.clone(),
        };
        // Not before something was seen of it, so that this is in the middle.
        if (self.reclaims)(id.number) && !log.is_empty() {
            rented.remove(&id);
            return Look {
                state: State::Running,
                ..look
            };
        }
        look
    }

    fn deliver(&self, folder: &Path, spec: &JobSpec, end: Result<i32, ()>) -> Finished {
        match end {
            Err(()) => return Finished::TimedOut,
            Ok(0) => {}
            Ok(code) => {
                let reason = format!("the program ended with code {code}");
                return Finished::Failed { reason };
            }
        }
        let mut outputs = BTreeMap::new();
        for name in &spec.outputs {
            let Ok(content) = fs::read(folder.join("out").join(name)) else {
                let reason = format!("its output {name:?} cannot be used: it is missing");
                return Finished::Failed { reason };
            };
            outputs.insert(name.clone(), self.content.put(&content).unwrap());
        }
        Finished::Succeeded { outputs }
    }
}

impl Backend for Cloud {
    fn name(&self) -> &str {
        "cloud"
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn poll_every(&self) -> Duration {
        Duration::from_millis(20)
    }

    fn accept(&self, _: &JobSpec) -> Result<(), String> {
        Ok(())
    }

    fn price<'a>(&'a self, _: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>> {
        Box::pin(async { Ok(*self.price.lock().unwrap()) })
    }

    fn place(&self, _: &JobSpec) -> Value {
        serde_json::json!({ "sandbox_tier": "cloud" })
    }

    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move { self.start(&launch) })
    }

    fn look(&self, id: LaunchId, from: u64) -> BoxFuture<'_, Result<Look, BackendError>> {
        Box::pin(async move { Ok(self.see(id, from)) })
    }

    fn clear(&self, id: LaunchId) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async move {
            if self.is_stuck.load(Ordering::SeqCst) {
                return Err(BackendError::Later("no connection".into()));
            }
            self.rented.lock().unwrap().remove(&id);
            Ok(())
        })
    }

    fn let_go(&self, _: LaunchId) {}
}
