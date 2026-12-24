//! An agent that hands heavy work to the compute fabric (FR-7.1).
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::*;
use harness_compute::{
    Approver, AskAbove, Backend, BackendError, BoxFuture, Finished, JobSpec, Jobs, Launch,
    LaunchId, Local, Look, Price, Settings, State,
};
use harness_core::{
    Archive, Outcome, Presence, StoredAudit, job_tools,
    trace::{Level, TraceConfig, Tracer, Traces},
};
use harness_ext::ToolOutput;
use harness_sandbox::{MachineFiles, MicroVm, ProcessSandbox};
use harness_store::{ContentHash, ContentStore, DataClass, Database, Id, Manifest, Origin, Record};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;

/// A backend that needs no time. Each output is a copy of the job's input, if it has one.
struct Quick {
    content: ContentStore,
    specs: Mutex<Vec<JobSpec>>,
    ending: Option<Finished>,
    /// Chunks that end well before `ending` comes true.
    good: usize,
    is_far: AtomicBool,
}

impl Backend for Quick {
    fn name(&self) -> &'static str {
        "quick"
    }

    fn is_remote(&self) -> bool {
        self.is_far.load(Ordering::SeqCst)
    }

    fn poll_every(&self) -> Duration {
        Duration::from_millis(20)
    }

    fn accept(&self, _: &JobSpec) -> Result<(), String> {
        Ok(())
    }

    fn price<'a>(&'a self, _: &'a JobSpec) -> BoxFuture<'a, Result<Price, BackendError>> {
        Box::pin(async { Ok(Price::Free) })
    }

    fn place(&self, _: &JobSpec) -> Value {
        json!({ "sandbox_tier": "microvm" })
    }

    fn launch(&self, launch: Launch) -> BoxFuture<'_, Result<(), BackendError>> {
        self.specs.lock().unwrap().push((*launch.spec).clone());
        Box::pin(async { Ok(()) })
    }

    fn look(&self, _: LaunchId, from: u64) -> BoxFuture<'_, Result<Look, BackendError>> {
        let specs = self.specs.lock().unwrap();
        let state = match (specs.last(), &self.ending) {
            (None, _) => State::Missing,
            (Some(_), Some(ending)) if specs.len() > self.good => State::Ended(ending.clone()),
            (Some(spec), _) => {
                let made = spec.inputs.values().next().copied();
                let made = made.unwrap_or_else(|| self.content.put(b"made").unwrap());
                let outputs = spec.outputs.iter().map(|name| (name.clone(), made));
                let outputs = outputs.collect::<BTreeMap<_, _>>();
                State::Ended(Finished::Succeeded { outputs })
            }
        };
        let log = b"step 1\nstep 2\n";
        let log = log
            .get(usize::try_from(from).unwrap()..)
            .unwrap_or_default();
        let log = log.to_vec();
        Box::pin(async { Ok(Look { log, state }) })
    }

    fn clear(&self, _: LaunchId) -> BoxFuture<'_, Result<(), BackendError>> {
        Box::pin(async { Ok(()) })
    }

    fn let_go(&self, _: LaunchId) {}
}

struct Lab {
    _dir: TempDir,
    archive: Archive,
    jobs: Arc<Jobs>,
    quick: Arc<Quick>,
    database: Arc<Database>,
}

impl Lab {
    fn new(ending: Option<Finished>) -> Self {
        Self::after(0, ending)
    }

    fn after(good: usize, ending: Option<Finished>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let content = ContentStore::open(&dir.path().join("content")).unwrap();
        let quick = Arc::new(Quick {
            content,
            specs: Mutex::default(),
            ending,
            good,
            is_far: AtomicBool::new(false),
        });
        Self::with(dir, "quick", quick.clone(), quick)
    }

    fn with(dir: TempDir, name: &str, backend: Arc<dyn Backend>, quick: Arc<Quick>) -> Self {
        let content = quick.content.clone();
        let manifest = Manifest::open(&dir.path().join("manifest")).unwrap();
        let database = Arc::new(Database::open(&dir.path().join("rizy.db")).unwrap());
        let settings = Settings {
            backend: name.into(),
            lease: Duration::from_secs(60),
            at_once: 1,
            ask_above: AskAbove::default(),
        };
        let audit = Arc::new(StoredAudit(database.clone()));
        let logs = dir.path().join("logs");
        let jobs = Jobs::new(database.clone(), content.clone(), audit, &logs, settings);
        Self {
            _dir: dir,
            archive: Archive { content, manifest },
            jobs: Arc::new(jobs.unwrap().with_backend(backend)),
            quick,
            database,
        }
    }

    /// An agent whose model does this. Each call is another one, as after a restart.
    async fn agent(&self, class: Option<DataClass>, call: (&'static str, Value)) -> String {
        let off = Tracer::off();
        self.recorded(class, Presence::Unattended, &off, vec![call])
            .await
    }

    /// Makes these calls one after the other, and returns the last answer.
    async fn recorded(
        &self,
        class: Option<DataClass>,
        presence: Presence,
        tracer: &Tracer,
        calls: Vec<(&'static str, Value)>,
    ) -> String {
        let steps = calls.into_iter().map(|call| Step::Calls(vec![call]));
        let steps = steps.collect();
        let mut rig = rig_with(steps, vec![], "", |config| {
            config.tools = job_tools(&self.jobs, &self.archive, presence);
            config.tracer = tracer.clone();
            config.archive = Some(self.archive.clone());
            config.data_class = class;
        });
        assert_eq!(rig.run("go").await, Outcome::Done);
        let transcript = rig.transcript();
        transcript[transcript.len() - 2].clone()
    }

    fn approver(&self) -> Approver {
        Approver::new(
            self.database.clone(),
            Arc::new(StoredAudit(self.database.clone())),
        )
    }

    /// Plays the user: waits for a question and answers it.
    async fn answer(&self, granted: bool) -> String {
        loop {
            if let Some(question) = self.approver().pending().unwrap().pop() {
                self.approver().decide(question.id, granted).unwrap();
                return question.job.to_string();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn raw(&self, content: &[u8]) -> ContentHash {
        self.classified(content, None)
    }

    fn classified(&self, content: &[u8], data_class: Option<DataClass>) -> ContentHash {
        let content = self.archive.content.put(content).unwrap();
        let from = "the user".into();
        let record = Record {
            content,
            parents: vec![],
            data_class,
            origin: Origin::Source { from },
        };
        let manifest = &self.archive.manifest;
        manifest.add(&record, &self.archive.content).unwrap()
    }
}

fn request(inputs: &Value) -> Value {
    json!({
        "program": "simulate", "args": ["--fast"], "inputs": inputs, "outputs": ["path"],
        "cpus": 1, "memory_mb": 512, "minutes": 5, "why": "to see it move",
    })
}

/// The first identifier of a job in a tool's answer.
fn job_in(said: &str) -> String {
    let mut words = said.split(|c: char| !c.is_ascii_alphanumeric() && c != '-');
    let id = words.find(|word| word.len() > 20 && word.parse::<Id>().is_ok());
    id.unwrap_or_else(|| panic!("no job in {said:?}")).into()
}

fn artefact_in(said: &str) -> ContentHash {
    let id = said
        .split("[artefact ")
        .nth(1)
        .and_then(|rest| rest.split(']').next());
    id.unwrap_or_else(|| panic!("{said}")).parse().unwrap()
}

#[tokio::test]
async fn an_agent_submits_a_job_and_another_one_collects_the_result() {
    let lab = Lab::new(None);
    let raw = lab.classified(b"start here", Some(DataClass::Public));
    let class = Some(DataClass::Internal);
    let submit = request(&json!({ "start": raw.to_string() }));
    let said = lab.agent(class, ("job_submit", submit)).await;
    let job = job_in(&said);
    let early = lab
        .agent(class, ("job_result", json!({ "job": job })))
        .await;
    assert!(
        early.starts_with("error: "),
        "there is nothing yet: {early}"
    );

    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 60 });
    let said = lab.agent(class, ("job_status", wait)).await;
    assert!(
        said.contains("succeeded") && said.contains("step 2") && said.contains("microvm"),
        "{said}"
    );
    let said = lab
        .agent(class, ("job_result", json!({ "job": job })))
        .await;
    assert!(
        said.contains("microvm"),
        "the tier belongs into the trace: {said}"
    );
    working.abort();

    let spec = lab.quick.specs.lock().unwrap()[0].clone();
    assert!(spec.untrusted, "a model chose this program");
    assert_eq!(
        spec.data_class, class,
        "the session decides that, not the model"
    );
    assert_eq!(spec.needs.memory, 512 << 20);
    assert_eq!(spec.needs.time, Duration::from_secs(300));

    let lineage = lab.archive.manifest.lineage(artefact_in(&said)).unwrap();
    assert_eq!(lineage.len(), 2);
    assert_eq!(lineage[1].0, raw, "a result walks back to its raw inputs");
    let Origin::Tool { settings, why, .. } = &lineage[0].1.origin else {
        panic!()
    };
    assert_eq!(why, "to see it move");
    assert_eq!(settings["job"]["program"], "simulate");
    assert_eq!(settings["output"], "path");
    let audit = lab.database.audit_log().unwrap();
    assert_eq!(
        audit
            .iter()
            .filter(|one| one.action == "job_started")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_failed_job_is_an_error_for_the_model() {
    let reason = "the program ended with code 3".into();
    let lab = Lab::new(Some(Finished::Failed { reason }));
    let said = lab.agent(None, ("job_submit", request(&json!({})))).await;
    let job = job_in(&said);
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 60 });
    let status = lab.agent(None, ("job_status", wait)).await;
    working.abort();
    assert!(
        status.contains("code 3") && status.contains("step 2"),
        "{status}"
    );
    let result = lab.agent(None, ("job_result", json!({ "job": job }))).await;
    assert!(
        result.starts_with("error: ") && result.contains("code 3"),
        "{result}"
    );
}

#[tokio::test]
async fn an_agent_can_ask_for_chunks() {
    let lab = Lab::new(None);
    let raw = lab.raw(b"start here");
    let mut submit = request(&json!({ "start": raw.to_string() }));
    submit["chunks"] = json!(3);
    // Longer than a job usually lives.
    submit["minutes"] = json!(5000);
    let job = job_in(&lab.agent(None, ("job_submit", submit)).await);
    let said = lab.agent(None, ("job_status", json!({ "job": job }))).await;
    assert!(
        said.contains("approval") && said.contains("250 hours"),
        "{said}"
    );
    lab.answer(true).await;
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 60 });
    let said = lab.agent(None, ("job_status", wait)).await;
    working.abort();
    assert!(
        said.contains("succeeded") && said.contains("3 of 3 chunks"),
        "{said}"
    );
    let said = lab.agent(None, ("job_result", json!({ "job": job }))).await;
    assert!(
        said.contains("1/path, 2/path, 3/path, checkpoint"),
        "{said}"
    );
    let lineage = lab.archive.manifest.lineage(artefact_in(&said)).unwrap();
    assert_eq!(lineage[1].0, raw);
}

/// It would hold a place practically for ever.
#[tokio::test]
async fn an_agent_cannot_ask_for_months() {
    let lab = Lab::new(None);
    for (minutes, chunks) in [(u64::MAX, None), (43_201, None), (1000, Some(44))] {
        let mut submit = request(&json!({}));
        submit["minutes"] = json!(minutes);
        if let Some(chunks) = chunks {
            submit["chunks"] = json!(chunks);
        }
        let said = lab.agent(None, ("job_submit", submit)).await;
        assert!(
            said.starts_with("error: ") && said.contains("30 days"),
            "{said}"
        );
    }
}

/// A request that needs approval.
fn long() -> Value {
    let mut submit = request(&json!({}));
    submit["minutes"] = json!(61);
    submit
}

struct Recorder {
    config: TraceConfig,
    tracer: Tracer,
}

impl Recorder {
    fn new(dir: &TempDir) -> Self {
        let config = TraceConfig {
            level: Level::Metadata,
            ..TraceConfig::off(dir.path())
        };
        let tracer = Tracer::new(&config, None).unwrap();
        Self { config, tracer }
    }

    /// The approvals in each step.
    fn approvals(&self) -> Vec<Vec<(String, bool)>> {
        let traces = Traces::open(&self.config.root).unwrap();
        let steps = traces.steps(self.tracer.session().unwrap()).unwrap();
        let approvals = steps.into_iter().map(|step| {
            let approvals = step.approvals.into_iter();
            approvals.map(|one| (one.action, one.granted)).collect()
        });
        approvals.collect()
    }
}

#[tokio::test]
async fn an_agent_waits_while_the_user_decides_and_the_trace_says_how() {
    for granted in [true, false] {
        let lab = Lab::new(None);
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new(&dir);
        let calls = vec![("job_submit", long())];
        let agent = lab.recorded(None, Presence::Attended, &recorder.tracer, calls);
        let answer = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            lab.answer(granted).await
        };
        let (said, job) = tokio::join!(agent, answer);
        assert!(said.contains(&job), "{said}");
        let expected = if granted { "approved" } else { "said no" };
        assert!(said.contains(expected), "{said}");
        assert_eq!(said.starts_with("error: "), !granted, "{said}");
        let approvals = recorder.approvals();
        assert_eq!(approvals[0], [("run_job".to_owned(), granted)]);
        assert!(approvals[1..].iter().all(Vec::is_empty));
        let audit = lab.database.audit_log().unwrap();
        assert!(audit.iter().any(|one| one.action == "approval_requested"));
        assert!(
            lab.quick.specs.lock().unwrap().is_empty(),
            "nobody works yet"
        );
    }
}

/// Only the call that needs the answer waits for it.
#[tokio::test]
async fn other_tools_go_on_while_a_call_waits_for_approval() {
    let lab = Lab::new(None);
    let log = Log::default();
    let seen = log.clone();
    let look = fake("look", move |_, _| {
        let seen = seen.clone();
        async move {
            seen.add("looked");
            Ok(ToolOutput::text("ok"))
        }
    });
    let calls = vec![("job_submit", long()), ("look", n(1))];
    let mut rig = rig_with(vec![Step::Calls(calls)], vec![look], "", |config| {
        config
            .tools
            .extend(job_tools(&lab.jobs, &lab.archive, Presence::Attended));
        config.archive = Some(lab.archive.clone());
    });
    let answer = async {
        let looked = async {
            while log.entries().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        let looked = tokio::time::timeout(Duration::from_secs(20), looked).await;
        lab.answer(true).await;
        looked.expect("it was held up");
    };
    let (outcome, ()) = tokio::join!(rig.run("go"), answer);
    assert_eq!(outcome, Outcome::Done);
    let transcript = rig.transcript();
    assert!(
        transcript
            .iter()
            .any(|line| line.contains("has approved it")),
        "{transcript:?}"
    );
}

#[tokio::test]
async fn an_agent_without_a_user_goes_on_and_learns_the_decision_later() {
    let lab = Lab::new(None);
    let dir = tempfile::tempdir().unwrap();
    let recorder = Recorder::new(&dir);
    let run = |calls| lab.recorded(None, Presence::Unattended, &recorder.tracer, calls);
    let said = run(vec![("job_submit", long())]).await;
    let job = job_in(&said);
    assert!(
        said.contains("has to approve") && said.contains("61 minutes"),
        "{said}"
    );
    let look = || ("job_status", json!({ "job": job }));
    let said = run(vec![look()]).await;
    assert!(said.contains("waits for the user's approval"), "{said}");
    // No answer is not a no.
    assert!(recorder.approvals().iter().all(Vec::is_empty));

    lab.answer(false).await;
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = ("job_status", json!({ "job": job, "wait_seconds": 60 }));
    let result = ("job_result", json!({ "job": job }));
    let before = recorder.approvals().len();
    let said = run(vec![wait, result, look()]).await;
    working.abort();
    assert!(said.contains("the user said no"), "{said}");
    let approvals = recorder.approvals().split_off(before);
    assert_eq!(approvals[0], [("run_job".to_owned(), false)]);
    assert!(
        approvals[1..].iter().all(Vec::is_empty),
        "only once: {approvals:?}"
    );
}

/// The result of a job that was refused is an error, but the decision still counts.
#[tokio::test]
async fn a_decision_is_recorded_even_if_the_call_fails() {
    let lab = Lab::new(None);
    let dir = tempfile::tempdir().unwrap();
    let recorder = Recorder::new(&dir);
    let job = job_in(&lab.agent(None, ("job_submit", long())).await);
    lab.answer(true).await;
    let calls = vec![("job_result", json!({ "job": job }))];
    let said = lab
        .recorded(None, Presence::Unattended, &recorder.tracer, calls)
        .await;
    assert!(
        said.starts_with("error: ") && said.contains("not ended"),
        "{said}"
    );
    assert_eq!(recorder.approvals()[0], [("run_job".to_owned(), true)]);
}

#[tokio::test]
async fn an_agent_cannot_approve_its_own_job() {
    let lab = Lab::new(None);
    let tools = job_tools(&lab.jobs, &lab.archive, Presence::Unattended);
    let names: Vec<_> = tools.iter().map(|tool| tool.name()).collect();
    assert_eq!(
        names,
        ["job_submit", "job_status", "job_result", "job_cancel"]
    );
    for name in ["approved", "granted", "ask_above"] {
        let mut submit = long();
        submit[name] = json!(true);
        let said = lab.agent(None, ("job_submit", submit)).await;
        assert!(said.starts_with("error: "), "{name}: {said}");
    }
    assert!(lab.approver().pending().unwrap().is_empty());
    let job = job_in(&lab.agent(None, ("job_submit", long())).await);
    let working = tokio::spawn(lab.jobs.clone().work());
    for tool in ["job_approve", "job_status", "job_result"] {
        lab.agent(None, (tool, json!({ "job": job }))).await;
    }
    tokio::time::sleep(Duration::from_millis(700)).await;
    working.abort();
    assert_eq!(lab.approver().pending().unwrap().len(), 1);
    assert!(lab.quick.specs.lock().unwrap().is_empty());
}

/// Hours of work can be in them.
#[tokio::test]
async fn finished_chunks_of_a_failed_job_can_be_collected() {
    let reason = "the program ended with code 3".into();
    let lab = Lab::after(2, Some(Finished::Failed { reason }));
    let mut submit = request(&json!({}));
    submit["chunks"] = json!(4);
    let job = job_in(&lab.agent(None, ("job_submit", submit)).await);
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 60 });
    lab.agent(None, ("job_status", wait)).await;
    working.abort();
    let said = lab.agent(None, ("job_result", json!({ "job": job }))).await;
    assert!(said.starts_with("result: "), "{said}");
    for part in [
        "failed",
        "code 3",
        "2 of 4 chunks",
        "1/path, 2/path, checkpoint",
    ] {
        assert!(said.contains(part), "{part}: {said}");
    }
    artefact_in(&said);
}

/// Otherwise a session without protection, which may use a cloud model, could read them.
/// Its log and its results would tell the session what is in them.
#[tokio::test]
async fn a_session_cannot_use_inputs_more_sensitive_than_itself() {
    let lab = Lab::new(None);
    let secret = lab.classified(b"secret", Some(DataClass::Proprietary));
    let submit = || {
        (
            "job_submit",
            request(&json!({ "start": secret.to_string() })),
        )
    };
    for class in [None, Some(DataClass::Public), Some(DataClass::Internal)] {
        let said = lab.agent(class, submit()).await;
        assert!(said.starts_with("error: "), "{class:?}: {said}");
        assert!(said.contains("proprietary"), "{class:?}: {said}");
    }
    let said = lab.agent(Some(DataClass::Proprietary), submit()).await;
    let job = job_in(&said);
    assert!(said.contains("Submitted"), "{said}");
    let said = lab.agent(None, ("job_status", json!({ "job": job }))).await;
    assert!(said.contains("proprietary"), "{said}");
    // What nobody has classified could be anything.
    let unknown = lab.raw(b"unknown").to_string();
    let submit = || ("job_submit", request(&json!({ "start": unknown })));
    let said = lab.agent(Some(DataClass::Internal), submit()).await;
    assert!(said.contains("nobody has said"), "{said}");
    let job = job_in(&lab.agent(None, submit()).await);
    let said = lab.agent(
        Some(DataClass::Public),
        ("job_status", json!({ "job": job })),
    );
    assert!(said.await.contains("nobody has said"));
}

#[tokio::test]
async fn only_data_known_to_be_harmless_leaves_this_computer() {
    use DataClass::*;
    let lab = Lab::new(None);
    lab.quick.is_far.store(true, Ordering::SeqCst);
    for (input, session, may_leave) in [
        (Some(Public), Some(Public), true),
        (Some(Public), Some(Internal), true),
        (Some(Public), None, false),
        (None, Some(Public), false),
        (Some(Public), Some(Proprietary), false),
        (Some(Proprietary), Some(Proprietary), false),
    ] {
        let raw = lab.classified(format!("{input:?}").as_bytes(), input);
        let submit = request(&json!({ "start": raw.to_string() }));
        let said = lab.agent(session, ("job_submit", submit)).await;
        assert_eq!(
            said.contains("Submitted"),
            may_leave,
            "{input:?} in {session:?}: {said}"
        );
    }
}

#[tokio::test]
async fn what_a_job_makes_is_as_sensitive_as_its_inputs() {
    let lab = Lab::new(None);
    let working = tokio::spawn(lab.jobs.clone().work());
    for (input, session, reader, result) in [
        (
            Some(DataClass::Internal),
            Some(DataClass::Internal),
            Some(DataClass::Proprietary),
            Some(DataClass::Proprietary),
        ),
        (
            Some(DataClass::Public),
            Some(DataClass::Internal),
            Some(DataClass::Internal),
            Some(DataClass::Internal),
        ),
        (
            Some(DataClass::Public),
            Some(DataClass::Public),
            Some(DataClass::Public),
            Some(DataClass::Public),
        ),
        // Nobody knows what was in the arguments.
        (Some(DataClass::Public), None, None, None),
        (None, None, None, None),
    ] {
        let raw = lab.classified(format!("{input:?}").as_bytes(), input);
        let submit = request(&json!({ "start": raw.to_string() }));
        let job = job_in(&lab.agent(session, ("job_submit", submit)).await);
        let wait = json!({ "job": job, "wait_seconds": 60 });
        lab.agent(reader, ("job_status", wait)).await;
        let said = lab
            .agent(reader, ("job_result", json!({ "job": job })))
            .await;
        let record = lab.archive.manifest.get(artefact_in(&said)).unwrap();
        assert_eq!(
            record.data_class, result,
            "{input:?} in {session:?}, read by {reader:?}"
        );
    }
    working.abort();
}

#[tokio::test]
async fn jobs_with_more_sensitive_data_are_out_of_reach() {
    let lab = Lab::new(None);
    let class = Some(DataClass::Proprietary);
    let submit = ("job_submit", request(&json!({})));
    let job = job_in(&lab.agent(class, submit).await);
    for class in [None, Some(DataClass::Public), Some(DataClass::Internal)] {
        for tool in ["job_status", "job_result", "job_cancel"] {
            let said = lab.agent(class, (tool, json!({ "job": job }))).await;
            assert!(said.starts_with("error: "), "{tool}: {said}");
            assert!(
                said.contains("proprietary") && !said.contains("simulate"),
                "{said}"
            );
        }
    }
    let id = job.parse().unwrap();
    assert!(!lab.database.job(id).unwrap().unwrap().is_cancelled);
    let said = lab
        .agent(class, ("job_cancel", json!({ "job": job })))
        .await;
    assert!(said.starts_with("result: "), "{said}");
    assert!(lab.database.job(id).unwrap().unwrap().is_cancelled);
}

#[tokio::test]
async fn an_input_without_a_record_is_refused() {
    let lab = Lab::new(None);
    let content = lab.archive.content.put(b"from nowhere").unwrap();
    let submit = request(&json!({ "start": content.to_string() }));
    let said = lab.agent(None, ("job_submit", submit)).await;
    assert!(
        said.starts_with("error: ") && said.contains("no artefact"),
        "{said}"
    );
}

#[tokio::test]
async fn nonsense_is_answered_and_does_not_end_the_run() {
    let lab = Lab::new(None);
    let unknown = Id::generate().to_string();
    for job in ["nonsense", &unknown] {
        for tool in ["job_status", "job_result", "job_cancel"] {
            let said = lab.agent(None, (tool, json!({ "job": job }))).await;
            assert!(
                said.starts_with("error: ") && said.contains("job"),
                "{tool}: {said}"
            );
        }
    }
}

/// The exit criterion of FR-7.1, with the real thing.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_short_simulation_runs_in_a_sandbox_and_its_trajectory_is_stored() {
    let lab = real_lab();
    let raw = lab.raw(b"0.5 0.0");

    // A weight on a spring, in 1000 small steps.
    let simulation = "
place, speed = map(float, open('in/start').read().split())
with open('out/path', 'w') as path:
    for step in range(1000):
        speed -= place * 0.01
        place += speed * 0.01
        path.write(f'{step} {place:.9f}\\n')
print('finished')
";
    let submit = json!({
        "program": "python3", "args": ["-c", simulation], "inputs": { "start": raw.to_string() },
        "outputs": ["path"], "cpus": 1, "memory_mb": 512, "minutes": 1, "why": "to see it move",
    });
    let job = job_in(&lab.agent(None, ("job_submit", submit)).await);
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 60 });
    let said = lab.agent(None, ("job_status", wait)).await;
    working.abort();
    assert!(
        said.contains("succeeded") && said.contains("finished"),
        "{said}"
    );
    let said = lab.agent(None, ("job_result", json!({ "job": job }))).await;
    let lineage = lab.archive.manifest.lineage(artefact_in(&said)).unwrap();
    assert_eq!(lineage[1].0, raw);
    let path = lab.archive.content.get(lineage[0].1.content).unwrap();
    let path = String::from_utf8(path).unwrap();
    assert_eq!(path.lines().count(), 1000);
    // After 10 units of time it is at 0.5 * cos(10).
    let last: f64 = path
        .lines()
        .last()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    assert!((last - 0.5 * 10_f64.cos()).abs() < 0.01, "{last}");
}

/// A lab whose jobs run in real virtual machines.
fn real_lab() -> Lab {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let folder = std::env::var_os("RIZY_VM_FILES").map(PathBuf::from);
    let usual = || Path::new(&std::env::var_os("HOME").unwrap()).join(".cache/rizy-vm");
    let files = MachineFiles::in_folder(&folder.unwrap_or_else(usual));
    let mut outer = ProcessSandbox::new(&home);
    outer.cgroups = Some(std::env::var_os("RIZY_TEST_CGROUPS").is_some());
    let content = ContentStore::open(&dir.path().join("content")).unwrap();
    let machine = Arc::new(MicroVm::new(outer, files));
    let work = dir.path().join("work");
    let local = Local::new(&work, &home, content.clone(), vec![machine]);
    let quick = Arc::new(Quick {
        content,
        specs: Mutex::default(),
        ending: None,
        good: 0,
        is_far: AtomicBool::new(false),
    });
    Lab::with(dir, "local", Arc::new(local), quick)
}

/// Each chunk gets a machine of its own.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_simulation_in_chunks_runs_in_virtual_machines() {
    let lab = real_lab();
    let raw = lab.raw(b"0");
    let count = "
import os
state = 'in/checkpoint' if os.path.exists('in/checkpoint') else 'in/start'
number = int(open(state).read())
with open('out/path', 'w') as path:
    for number in range(number + 1, number + 6):
        path.write(f'{number}\\n')
open('out/checkpoint', 'w').write(str(number))
print('in the machine:', *sorted(os.listdir('in')))
";
    let submit = json!({
        "program": "python3", "args": ["-c", count], "inputs": { "start": raw.to_string() },
        "outputs": ["path"], "chunks": 3, "cpus": 1, "memory_mb": 512, "minutes": 1,
        "why": "to see it count",
    });
    let job = job_in(&lab.agent(None, ("job_submit", submit)).await);
    let working = tokio::spawn(lab.jobs.clone().work());
    let wait = json!({ "job": job, "wait_seconds": 90 });
    let said = lab.agent(None, ("job_status", wait)).await;
    working.abort();
    assert!(
        said.contains("succeeded") && said.contains("3 of 3 chunks"),
        "{said}"
    );
    assert_eq!(
        said.matches("in the machine: checkpoint start\n").count(),
        2,
        "{said}"
    );
    let end = lab.jobs.status(job.parse().unwrap()).unwrap();
    let harness_compute::JobState::Ended(end) = end.state else {
        panic!("{end:?}")
    };
    let read = |name: &str| lab.archive.content.get(end.outputs[name]).unwrap();
    let path = [read("1/path"), read("2/path"), read("3/path")].concat();
    let expected: String = (1..=15).map(|number| format!("{number}\n")).collect();
    assert_eq!(String::from_utf8(path).unwrap(), expected);
    assert_eq!(read("checkpoint"), b"15");
}
