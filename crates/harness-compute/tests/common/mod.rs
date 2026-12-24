//! A computer whose sandbox only pretends, and a service far away that only pretends too.
#![allow(dead_code, reason = "not every test program needs everything")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[cfg(target_os = "linux")]
mod cloud;
#[cfg(target_os = "linux")]
mod colab;

#[cfg(target_os = "linux")]
#[allow(unused_imports, reason = "not every test program needs them")]
pub use cloud::{Cloud, Open};
#[cfg(target_os = "linux")]
#[allow(unused_imports, reason = "not every test program needs it")]
pub use colab::World;
use harness_compute::{
    Approver, AskAbove, Backend, BackendError, BoxFuture, Finished, JobEnd, JobSpec, JobState,
    Jobs, Launch, LaunchId, Local, Look, Most, Needs, Price, Settings, State,
};
use harness_sandbox::{AuditLog, Command, Ended, Recorder, Sandbox, SandboxError, Tier, Watcher};
use harness_store::{ContentHash, ContentStore, DataClass, Database, Id};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{Instant, sleep, timeout};

/// What a program does to its folder. The number is its exit code.
type Act = Box<dyn Fn(&Path, &Watcher) -> i32 + Send + Sync>;

/// Runs programs that are functions of the test.
pub struct Pretend {
    pub tier: Tier,
    pub hosts: Vec<String>,
    /// How long each program takes. One with a shorter limit is stopped.
    pub takes: Duration,
    pub broken: Option<&'static str>,
    /// What each program writes at once.
    pub says: &'static str,
    act: Act,
    pub commands: Mutex<Vec<Command>>,
    /// Programs that ran to their end.
    pub ended: Mutex<usize>,
}

impl Pretend {
    pub fn new(act: impl Fn(&Path, &Watcher) -> i32 + Send + Sync + 'static) -> Self {
        Self {
            tier: Tier::Process,
            hosts: Vec::new(),
            takes: Duration::ZERO,
            broken: None,
            says: "",
            act: Box::new(act),
            commands: Mutex::default(),
            ended: Mutex::default(),
        }
    }

    /// One whose programs write "done" to `out/result`.
    pub fn working() -> Self {
        Self::new(|folder, _| {
            fs::write(folder.join("out/result"), "done").unwrap();
            0
        })
    }

    pub fn count(&self) -> usize {
        self.commands.lock().unwrap().len()
    }
}

impl Sandbox for Pretend {
    fn tier(&self) -> Tier {
        self.tier
    }

    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async { Ok(()) })
    }

    fn hosts(&self, _: &Command) -> Vec<String> {
        self.hosts.clone()
    }

    fn run_watched(
        &self,
        command: Command,
        _: Recorder,
        watcher: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        Box::pin(async move {
            if let Some(reason) = self.broken {
                let (tier, reason) = (self.tier, reason.into());
                return Err(SandboxError::Unavailable { tier, reason });
            }
            self.commands.lock().unwrap().push(command.clone());
            watcher(self.says.as_bytes());
            let limit = command.timeout.expect("every job has a time limit");
            sleep(self.takes.min(limit)).await;
            if self.takes > limit {
                let (code, timed_out) = (137, true);
                return Ok(Ended {
                    code,
                    timed_out,
                    ..Ended::default()
                });
            }
            let code = (self.act)(&command.folder.unwrap(), &watcher);
            *self.ended.lock().unwrap() += 1;
            Ok(Ended {
                code,
                ..Ended::default()
            })
        })
    }
}

/// An audit log in memory.
#[derive(Default)]
pub struct Notes {
    pub entries: Mutex<Vec<(String, Value)>>,
    /// The action that cannot be written.
    pub rejects: Option<&'static str>,
}

impl Notes {
    pub fn actions(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap();
        entries.iter().map(|(action, _)| action.clone()).collect()
    }
}

impl AuditLog for Notes {
    fn write(&self, _: &str, action: &str, detail: &Value) -> Result<(), String> {
        if self.rejects == Some(action) {
            return Err("the disk is full".into());
        }
        let entry = (action.into(), detail.clone());
        self.entries.lock().unwrap().push(entry);
        Ok(())
    }
}

/// A service that goes on working when nobody watches it.
pub struct Far {
    pub every: Duration,
    pub takes: Duration,
    /// The program whose start makes our own code crash.
    pub crashes_at: Option<&'static str>,
    /// It can not be reached before this look.
    pub reachable_from: usize,
    pub launched: Mutex<HashMap<LaunchId, Instant>>,
    pub all_launches: Mutex<Vec<LaunchId>>,
    pub looks: Mutex<Vec<Instant>>,
    pub cleared: Mutex<Vec<LaunchId>>,
    /// The most launches that there were at the same time.
    pub most: Mutex<usize>,
}

impl Default for Far {
    fn default() -> Self {
        Self {
            every: Duration::from_millis(50),
            takes: Duration::ZERO,
            crashes_at: None,
            reachable_from: 0,
            launched: Mutex::default(),
            all_launches: Mutex::default(),
            looks: Mutex::default(),
            cleared: Mutex::default(),
            most: Mutex::default(),
        }
    }
}

impl Backend for Far {
    fn name(&self) -> &str {
        "far"
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn poll_every(&self) -> Duration {
        self.every
    }

    fn accept(&self, _: &JobSpec) -> Result<(), String> {
        Ok(())
    }

    fn price<'a>(&'a self, _: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>> {
        Box::pin(async { Ok(Price::Free) })
    }

    fn place(&self, _: &JobSpec) -> Value {
        serde_json::json!({ "sandbox_tier": "far" })
    }

    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>> {
        self.all_launches.lock().unwrap().push(launch.id);
        assert_ne!(self.crashes_at, Some(&*launch.spec.program), "planned");
        let mut launched = self.launched.lock().unwrap();
        launched.insert(launch.id, Instant::now());
        let mut most = self.most.lock().unwrap();
        *most = launched.len().max(*most);
        Box::pin(async { Ok(()) })
    }

    fn look(&self, id: LaunchId, _: u64) -> BoxFuture<'_, Result<Look, BackendError>> {
        let mut looks = self.looks.lock().unwrap();
        looks.push(Instant::now());
        let is_reachable = looks.len() > self.reachable_from;
        let state = match self.launched.lock().unwrap().get(&id) {
            None => State::Missing,
            Some(start) if start.elapsed() < self.takes => State::Running,
            Some(_) => State::Ended(Finished::Succeeded {
                outputs: BTreeMap::new(),
            }),
        };
        Box::pin(async move {
            if is_reachable {
                Ok(Look {
                    log: Vec::new(),
                    state,
                })
            } else {
                Err(BackendError::Later("no connection".into()))
            }
        })
    }

    fn clear(&self, id: LaunchId) -> BoxFuture<'_, Result<(), BackendError>> {
        self.launched.lock().unwrap().remove(&id);
        self.cleared.lock().unwrap().push(id);
        Box::pin(async { Ok(()) })
    }

    fn let_go(&self, _: LaunchId) {}
}

/// Everything that jobs need, in a folder of its own.
pub struct Site {
    pub dir: Place,
    pub content: ContentStore,
    pub notes: Arc<Notes>,
    pub lease: Duration,
    pub ask_above: AskAbove,
}

/// A folder that may be deleted at the end.
pub enum Place {
    Own(TempDir),
    Given(PathBuf),
}

impl Place {
    pub fn path(&self) -> &Path {
        match self {
            Self::Own(dir) => dir.path(),
            Self::Given(path) => path,
        }
    }
}

impl Site {
    pub fn new() -> Self {
        Self::of(Place::Own(tempfile::tempdir().unwrap()))
    }

    /// One that several processes share.
    pub fn at(folder: &Path, lease: Duration) -> Self {
        let mut site = Self::of(Place::Given(folder.into()));
        site.lease = lease;
        site
    }

    fn of(dir: Place) -> Self {
        let content = ContentStore::open(&dir.path().join("content")).unwrap();
        Self {
            dir,
            content,
            notes: Arc::default(),
            lease: Duration::from_secs(60),
            ask_above: AskAbove::default(),
        }
    }

    pub fn database(&self) -> Arc<Database> {
        Arc::new(Database::open(&self.dir.path().join("rizy.db")).unwrap())
    }

    /// What an interface has, and no agent.
    pub fn approver(&self) -> Approver {
        Approver::new(self.database(), self.notes.clone())
    }

    pub fn work_folder(&self) -> PathBuf {
        self.dir.path().join("work")
    }

    pub fn local(&self, sandbox: Arc<dyn Sandbox>) -> Local {
        let home = self.dir.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let mut local = Local::new(
            &self.work_folder(),
            &home,
            self.content.clone(),
            vec![sandbox],
        );
        local.most = Most {
            cpus: 4,
            memory: 4 << 30,
            output: 1 << 20,
        };
        local
    }

    pub fn jobs(&self, backend: impl Backend + 'static) -> Arc<Jobs> {
        self.jobs_with(Arc::new(backend))
    }

    /// Another call plays another start of Rizy, with the same files.
    pub fn jobs_with(&self, backend: Arc<dyn Backend>) -> Arc<Jobs> {
        let settings = Settings {
            backend: backend.name().into(),
            lease: self.lease,
            at_once: 2,
            ask_above: self.ask_above,
        };
        let logs = self.dir.path().join("logs");
        let (content, notes) = (self.content.clone(), self.notes.clone());
        let jobs = Jobs::new(self.database(), content, notes, &logs, settings);
        Arc::new(jobs.unwrap().with_backend(backend))
    }
}

pub fn spec(program: &str) -> JobSpec {
    let needs = Needs {
        cpus: 1,
        memory: 512 << 20,
        gpu: None,
        time: Duration::from_secs(20),
    };
    let mut spec = JobSpec::new(program, needs);
    spec.data_class = Some(DataClass::Public);
    spec
}

pub fn script(script: &str) -> JobSpec {
    let mut spec = spec("bash");
    spec.args = vec!["-c".into(), script.into()];
    spec
}

pub fn with_result(mut spec: JobSpec) -> JobSpec {
    spec.outputs = vec!["result".into()];
    spec
}

/// Works until this job has ended.
pub async fn finish(jobs: &Arc<Jobs>, id: Id) -> JobEnd {
    let until_done = async {
        loop {
            if let JobState::Ended(end) = jobs.status(id).unwrap().state {
                return end;
            }
            sleep(Duration::from_millis(20)).await;
        }
    };
    let worked = timeout(Duration::from_secs(120), async {
        tokio::select! {
            end = until_done => end,
            stopped = Arc::clone(jobs).work() => panic!("{stopped:?}"),
        }
    });
    worked.await.expect("the job never ended")
}

pub async fn run(jobs: &Arc<Jobs>, spec: JobSpec) -> JobEnd {
    let id = jobs.submit(spec).await.unwrap();
    finish(jobs, id).await
}

pub fn result(site: &Site, end: &JobEnd) -> Vec<u8> {
    let hash: &ContentHash = end
        .outputs
        .get("result")
        .unwrap_or_else(|| panic!("{end:?}"));
    site.content.get(*hash).unwrap()
}

/// A weight on a spring: 100 steps, in as many chunks as it is told. It says which chunk it
/// computes and which files it got.
const SPRING: &str = "
import os, time
chunk = int(os.environ.get('RIZY_CHUNK', 1))
chunks = int(os.environ.get('RIZY_CHUNKS', 1))
print('chunk', chunk, 'has', *sorted(os.listdir('in')), flush=True)
time.sleep(float(os.environ.get('PAUSE', 0)))
state = 'in/checkpoint' if chunk > 1 else 'in/start'
place, speed = map(float, open(state).read().split())
with open('out/path', 'w') as path:
    for step in range((chunk - 1) * 100 // chunks, chunk * 100 // chunks):
        speed -= place * 0.1
        place += speed * 0.1
        path.write(f'{step} {place!r}\\n')
open('out/checkpoint', 'w').write(f'{place!r} {speed!r}')
";

/// The simulation in one piece, or in chunks that each take a moment.
pub fn spring(site: &Site, chunks: Option<u32>, pause: &str) -> JobSpec {
    let mut spec = spec("python3");
    spec.args = vec!["-c".into(), SPRING.into()];
    spec.env.insert("PAUSE".into(), pause.into());
    let start = site.content.put(b"0.5 0.0").unwrap();
    spec.inputs.insert("start".into(), start);
    spec.outputs = vec!["path".into()];
    if chunks.is_none() {
        spec.outputs.push("checkpoint".into());
    }
    spec.chunks = chunks;
    spec
}

/// Its places at all steps, and its last state.
pub fn moved(site: &Site, end: &JobEnd) -> (Vec<f64>, Vec<f64>) {
    let text = |hash: &ContentHash| String::from_utf8(site.content.get(*hash).unwrap()).unwrap();
    let paths = end
        .outputs
        .iter()
        .filter(|(name, _)| name.ends_with("path"));
    let path: String = paths.map(|(_, hash)| text(hash)).collect();
    let mut places = Vec::new();
    for (number, line) in path.lines().enumerate() {
        let (step, place) = line.split_once(' ').unwrap();
        assert_eq!(step, number.to_string(), "the steps are in order");
        places.push(place.parse().unwrap());
    }
    let last = text(&end.outputs["checkpoint"]);
    let last = last.split(' ').map(|one| one.parse().unwrap());
    (places, last.collect())
}

/// Equal but for the last digits.
pub fn assert_same(one: &(Vec<f64>, Vec<f64>), two: &(Vec<f64>, Vec<f64>)) {
    for (one, two) in [(&one.0, &two.0), (&one.1, &two.1)] {
        assert_eq!(one.len(), two.len());
        let mut pairs = one.iter().zip(two);
        assert!(pairs.all(|(one, two)| (one - two).abs() < 1e-9));
    }
}

/// Works until so many chunks are finished, and then stops as Rizy does.
pub async fn work_until_chunk(jobs: &Arc<Jobs>, id: Id, chunk: u32) {
    let seen = wait_for_chunk(jobs, id, chunk);
    tokio::select! {
        () = seen => {}
        stopped = Arc::clone(jobs).work() => panic!("{stopped:?}"),
    }
}

pub async fn wait_for_chunk(jobs: &Jobs, id: Id, chunk: u32) {
    let until = async {
        loop {
            match jobs.status(id).unwrap().state {
                JobState::Running {
                    finished_chunks, ..
                } if finished_chunks >= chunk => return,
                JobState::Ended(end) => panic!("it is over: {end:?}"),
                _ => sleep(Duration::from_millis(5)).await,
            }
        }
    };
    let seen = timeout(Duration::from_secs(60), until).await;
    seen.expect("the chunk was never finished");
}

/// How often each chunk was started, going by the log.
pub fn starts(jobs: &Jobs, id: Id) -> BTreeMap<u32, usize> {
    let log = String::from_utf8(jobs.log(id, 0).unwrap()).unwrap();
    let mut starts = BTreeMap::new();
    for line in log.lines().filter_map(|line| line.strip_prefix("chunk ")) {
        let chunk = line.split(' ').next().unwrap().parse().unwrap();
        *starts.entry(chunk).or_default() += 1;
    }
    starts
}
