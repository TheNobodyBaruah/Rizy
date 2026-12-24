//! The process sandbox, which uses bubblewrap (FR-6.3, FR-6.5).

use crate::{
    BoxFuture, Command, Credentials, Ended, Gate, Network, Recorder, Sandbox, SandboxError, Tier,
    Watcher,
    credentials::{self, Live},
    gate::Task,
    grants, syscalls,
    way_out::{PORT, receive},
};
use harness_types::secrets;
use rustix::{
    fs::{MemfdFlags, memfd_create},
    io::{FdFlags, fcntl_setfd},
};
use serde_json::Value;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File},
    io::{self, Seek, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, RawFd},
        unix::{ffi::OsStrExt, fs::FileExt, net::UnixStream, process::ExitStatusExt},
    },
    path::{Path, PathBuf},
    pin::pin,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command as Process},
    sync::{OnceCell, oneshot},
    time::{Instant, timeout, timeout_at},
};

/// How long an empty sandbox may take.
const CHECK_LIMIT: Duration = Duration::from_secs(20);

/// The home folder that a program sees.
const SANDBOX_HOME: &str = "/tmp";

/// Where a program finds the helper that opens the way to the gate.
const HELPER: &str = "/run/rizy/way-out";

/// Where programs look for the certificates that they trust.
pub(crate) const TRUSTED: &str = "/etc/ssl/certs/ca-certificates.crt";

/// Variables that name that file, for programs that look elsewhere.
const TRUSTED_ENV: [&str; 7] = [
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "PIP_CERT",
    "GIT_SSL_CAINFO",
    "NODE_EXTRA_CA_CERTS",
    "CARGO_HTTP_CAINFO",
];

/// Variables that name the gate.
const PROXY_ENV: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy"];

/// How long to wait for the last output of a program that was stopped.
const LAST_WORDS: Duration = Duration::from_secs(2);

/// What services need to know to be reached, for `systemd-run` only.
const SYSTEMD_ENV: [&str; 2] = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"];

/// What every program finds in its environment.
pub(crate) const STANDARD_ENV: [(&str, &str); 4] = [
    ("PATH", "/usr/local/bin:/usr/bin:/bin"),
    ("HOME", SANDBOX_HOME),
    ("TMPDIR", "/tmp"),
    ("LANG", "C.UTF-8"),
];

/// What it finds there in addition if there is a gate.
pub(crate) fn network_env(gate: &Gate) -> Vec<(String, String)> {
    let proxy = format!("http://127.0.0.1:{PORT}");
    let proxy = PROXY_ENV.iter().map(|name| (*name, proxy.as_str()));
    let trusted = TRUSTED_ENV.iter().map(|name| (*name, TRUSTED));
    let all = proxy.chain(trusted).chain(gate.placeholders());
    all.map(|(name, value)| (name.into(), value.into()))
        .collect()
}

/// Refuses a command that would hand a real key to its program.
pub(crate) fn check_secrets(command: &Command) -> Result<(), SandboxError> {
    let refused = |reason| Err(SandboxError::Refused { reason });
    for (name, value) in &command.env {
        if secrets::find(value).is_some() {
            return refused(format!("{name} holds a real credential"));
        }
    }
    let mut rest = command.args.iter().map(|argument| argument.as_bytes());
    let is_real = |bytes: &[u8]| secrets::find(&String::from_utf8_lossy(bytes)).is_some();
    if rest.any(is_real) || is_real(&command.stdin) {
        return refused("its arguments or input hold a real credential".into());
    }
    Ok(())
}

/// Lets a process that is yet to be started inherit open files.
///
/// # Safety
/// They must stay open until it was started.
pub(crate) unsafe fn share(process: &mut Process, files: Vec<RawFd>) {
    let share = move || {
        for number in &files {
            // SAFETY: the caller keeps it open.
            let file = unsafe { BorrowedFd::borrow_raw(*number) };
            fcntl_setfd(file, FdFlags::empty())?;
        }
        Ok(())
    };
    // SAFETY: between fork and exec, `share` makes only system calls. It neither allocates nor
    // frees anything.
    unsafe { process.pre_exec(share) };
}

/// Bounds on each program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// How long a program may take whose caller did not say.
    pub timeout: Duration,
    /// Bytes of memory: for all processes together with cgroups, or else for each of them.
    pub memory: u64,
    /// The most memory that a command may ask for instead.
    pub most_memory: u64,
    /// Processes and threads at the same time.
    pub processes: u32,
    /// Bytes kept of its output, and as many of its errors. The rest is dropped.
    pub output: usize,
    /// Bytes in its own `/tmp`.
    pub scratch: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
            memory: 2 << 30,
            most_memory: 2 << 30,
            processes: 256,
            output: 4 << 20,
            scratch: 256 << 20,
        }
    }
}

impl Limits {
    /// How much memory a command gets.
    pub(crate) fn memory_for(&self, command: &Command) -> Result<u64, SandboxError> {
        match command.memory {
            Some(asked) if asked > self.most_memory => Err(SandboxError::Refused {
                reason: format!(
                    "it asks for {} MB of memory, and at most {} MB are allowed",
                    asked >> 20,
                    self.most_memory >> 20
                ),
            }),
            asked => Ok(asked.unwrap_or(self.memory)),
        }
    }
}

/// Keeps programs apart with the means of the operating system: they see the system's programs,
/// the files they were granted and nothing else. For work that is trusted not to attack the
/// kernel.
#[derive(Debug)]
pub struct ProcessSandbox {
    /// Bubblewrap. It is not looked up in `PATH`, which others can change.
    pub program: PathBuf,
    /// Bounds on each program.
    pub limits: Limits,
    /// Whether memory is limited with cgroups. If absent, that is found out on first use.
    pub cgroups: Option<bool>,
    /// What programs may see of the user's credentials. Nothing, unless the user says so.
    pub credentials: Credentials,
    /// What programs may reach on the internet. Nothing, unless the user says so.
    pub network: Network,
    pub(crate) home: PathBuf,
    found: OnceCell<bool>,
}

impl ProcessSandbox {
    /// A sandbox that hides the credentials in the user's `home` folder, even from programs that
    /// may see that folder.
    #[must_use]
    pub fn new(home: &Path) -> Self {
        Self {
            program: "/usr/bin/bwrap".into(),
            limits: Limits::default(),
            cgroups: None,
            credentials: Credentials::default(),
            network: Network::default(),
            home: home.into(),
            found: OnceCell::new(),
        }
    }

    /// Whether the memory limit holds for all processes of a program together. Otherwise it holds
    /// for each of them, and the number of processes is limited.
    pub async fn uses_cgroups(&self) -> bool {
        let look = || async {
            let mut trial = self.systemd(self.limits.memory);
            trial.arg("/usr/bin/true").stdin(Stdio::null());
            trial.stdout(Stdio::null()).stderr(Stdio::null());
            let ended = timeout(CHECK_LIMIT, trial.status()).await;
            ended.is_ok_and(|status| status.is_ok_and(|status| status.success()))
        };
        match self.cgroups {
            Some(known) => known,
            None => *self.found.get_or_init(look).await,
        }
    }

    /// Runs what follows with limits on all of it together.
    pub(crate) fn systemd(&self, memory: u64) -> Process {
        let mut process = Process::new("/usr/bin/systemd-run");
        process.args(["--user", "--scope", "--quiet", "--collect"]);
        // Otherwise it replaces `$` expressions in the program's arguments. Versions that do not
        // know this fail, and then cgroups are not used.
        process.arg("--expand-environment=no");
        // Otherwise the arguments become the description, which ends up in the system's log.
        process.arg("--description=Rizy sandbox");
        for limit in [
            format!("MemoryMax={memory}"),
            "MemorySwapMax=0".into(),
            // Otherwise systemd stops bubblewrap too, before it can say what happened.
            "OOMPolicy=continue".into(),
            // Bubblewrap takes a few of its own.
            format!("TasksMax={}", u64::from(self.limits.processes) + 8),
        ] {
            process.arg("--property").arg(limit);
        }
        process.arg("--").env_clear().kill_on_drop(true);
        let known = SYSTEMD_ENV.iter();
        process.envs(known.filter_map(|name| Some((name, env::var_os(name)?))));
        process
    }

    fn unavailable(reason: impl Into<String>) -> SandboxError {
        SandboxError::Unavailable {
            tier: Tier::Process,
            reason: reason.into(),
        }
    }

    async fn start(&self, command: &Command, record: Recorder) -> Result<Running, SandboxError> {
        let refused = |reason| SandboxError::Refused { reason };
        let (asked, home) = (command.clone(), self.home.clone());
        // This looks through folders, which can take a moment.
        let credentials = self.credentials.clone();
        let look = move || {
            let mut shown = grants::show(&asked, &home)?;
            grants::show_credentials(&credentials, &home, Path::new(SANDBOX_HOME), &mut shown)?;
            Ok(shown)
        };
        let shown = tokio::task::spawn_blocking(look).await;
        let shown = shown.map_err(|error| Self::unavailable(error.to_string()))?;
        let shown = shown.map_err(refused)?;
        let way_out = if self.network.is_open() {
            Some(WayOut::prepare(&self.network, record).map_err(Self::unavailable)?)
        } else {
            None
        };
        let options = self.options(command, shown.options, way_out.as_ref());
        let filter = syscalls::filter(way_out.is_some());
        let filter =
            filter.ok_or_else(|| Self::unavailable("this kind of processor is not supported"))?;
        let files = Files::new(&options, &filter);
        let files = files.map_err(|error| Self::unavailable(error.to_string()))?;

        let memory = self.limits.memory_for(command)?;
        let cgroups = self.uses_cgroups().await;
        let mut process = if cgroups {
            let mut process = self.systemd(memory);
            process.arg(&self.program);
            process
        } else {
            let mut process = Process::new(&self.program);
            process.env_clear().kill_on_drop(true);
            process
        };
        for (option, file) in files.named() {
            process.arg(option).arg(file.as_raw_fd().to_string());
        }
        process.arg("--");
        if let Some(way_out) = &way_out {
            let number = way_out.inner.as_raw_fd().to_string();
            process.args([HELPER, &number]);
        }
        process.args(["/usr/bin/prlimit", "--core=0"]);
        process.arg(format!("--nproc={}", self.limits.processes));
        if !cgroups {
            process.arg(format!("--as={memory}"));
        }
        process.arg("--").arg(&command.program).args(&command.args);
        process.stdin(Stdio::piped()).stdout(Stdio::piped());
        process.stderr(Stdio::piped());
        let shared = files.named().map(|(_, file)| file.as_raw_fd());
        let shared = shown.open.iter().map(AsRawFd::as_raw_fd).chain(shared);
        let own = way_out.iter();
        let own = own.flat_map(|own| [own.inner.as_raw_fd(), own.certificate.as_raw_fd()]);
        let shared = shared.chain(own);
        // SAFETY: `files`, `shown` and `way_out` keep these open until after the process was started.
        unsafe { share(&mut process, shared.collect()) };
        let child = process.spawn().map_err(|error| {
            let program = self.program.display();
            Self::unavailable(format!("{program} cannot be started: {error}"))
        })?;
        Ok(Running {
            child,
            files,
            // This also closes our copy of the helper's socket.
            gate: way_out.map(WayOut::open),
        })
    }

    /// What the sandbox is made of, in the order in which it is put together.
    fn options(
        &self,
        command: &Command,
        granted: Vec<OsString>,
        way_out: Option<&WayOut>,
    ) -> Vec<OsString> {
        let mut options = Vec::<OsString>::new();
        let mut add = |parts: &[&str]| options.extend(parts.iter().map(OsString::from));
        add(&["--unshare-all", "--unshare-user", "--disable-userns"]);
        add(&["--die-with-parent", "--new-session", "--cap-drop", "ALL"]);
        add(&["--hostname", "sandbox", "--clearenv"]);
        for (name, value) in STANDARD_ENV {
            add(&["--setenv", name, value]);
        }
        for (name, value) in &command.env {
            add(&["--setenv", name, value]);
        }
        add(&["--ro-bind", "/usr", "/usr"]);
        for place in ["/bin", "/sbin", "/lib", "/lib32", "/lib64"] {
            match fs::read_link(place) {
                Ok(target) => add(&["--symlink", &target.to_string_lossy(), place]),
                Err(_) => add(&["--ro-bind-try", place, place]),
            }
        }
        // What programs need to start and to know the time, and public certificates.
        for place in ["/etc/alternatives", "/etc/ld.so.cache", "/etc/localtime"] {
            add(&["--ro-bind-try", place, place]);
        }
        if let Some(way_out) = way_out {
            let certificate = way_out.certificate.as_raw_fd().to_string();
            add(&["--ro-bind-data", &certificate, TRUSTED]);
            for (name, value) in network_env(&way_out.gate) {
                add(&["--setenv", &name, &value]);
            }
            let helper = way_out.helper.to_string_lossy();
            add(&["--ro-bind", &helper, HELPER]);
        } else {
            add(&["--ro-bind-try", "/etc/ssl/certs", "/etc/ssl/certs"]);
        }
        let scratch = self.limits.scratch.to_string();
        add(&["--proc", "/proc", "--dev", "/dev"]);
        add(&["--size", &scratch, "--tmpfs", "/tmp"]);
        options.extend(granted);
        options.extend(["--remount-ro", "/"].map(OsString::from));
        options
    }

    /// Runs a program that this crate trusts, or that was checked.
    pub(crate) async fn execute(
        &self,
        command: Command,
        limit: Duration,
        record: Recorder,
        watcher: &Watcher,
    ) -> Result<Ended, SandboxError> {
        let deadline = Instant::now() + limit;
        let Running {
            mut child,
            files,
            gate,
        } = self.start(&command, record).await?;
        let (stdin, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        let mut ended = Ended::default();
        let (mut more_out, mut more_err) = (false, false);
        let mut values = self.credentials.values();
        let own = gate.iter().flat_map(|open| open.gate.values());
        values.extend(own.map(<[u8]>::to_vec));
        let (mut live_out, mut live_err) =
            (Live::new(watcher, &values), Live::new(watcher, &values));
        let status = {
            let feed = async {
                if let Some(mut stdin) = stdin {
                    // A program need not read its input.
                    let _ = stdin.write_all(&command.stdin).await;
                }
            };
            let keep = self.limits.output;
            let mut talk = pin!(async {
                tokio::join!(
                    feed,
                    read(
                        stdout,
                        keep,
                        &mut ended.stdout,
                        &mut more_out,
                        &mut live_out
                    ),
                    read(
                        stderr,
                        keep,
                        &mut ended.stderr,
                        &mut more_err,
                        &mut live_err
                    ),
                )
            });
            let mut is_silent = false;
            let finish = async {
                talk.as_mut().await;
                is_silent = true;
                child.wait().await
            };
            match timeout_at(deadline, finish).await {
                Ok(status) => Some(status),
                Err(_) => {
                    // Bubblewrap takes the whole sandbox with it, down to the last process.
                    let _ = child.kill().await;
                    if !is_silent {
                        let _ = timeout(LAST_WORDS, talk).await;
                    }
                    None
                }
            }
        };
        live_out.finish();
        live_err.finish();
        ended.truncated = more_out || more_err;
        for text in [&mut ended.stdout, &mut ended.stderr] {
            self.credentials.redact(text);
            for value in gate.iter().flat_map(|open| open.gate.values()) {
                credentials::remove(text, value);
            }
        }
        let report = files.report();
        match (&status, report.code) {
            (Some(Ok(_)), Some(code)) => ended.code = code,
            // Its first process existed, though nobody can say how far it got.
            (None, _) if report.has_child => (ended.code, ended.timed_out) = (137, true),
            (Some(Ok(status)), None) if report.has_child && status.signal().is_some() => {
                return Err(SandboxError::Lost {
                    tier: Tier::Process,
                    reason: status.to_string(),
                });
            }
            _ => {
                let said = String::from_utf8_lossy(&ended.stderr);
                let said = said.trim();
                let reason = match (&status, said) {
                    (None, "") => "bubblewrap did not answer in time",
                    (Some(_), "") => "bubblewrap ended without saying why",
                    (_, said) => said,
                };
                return Err(Self::unavailable(reason));
            }
        }
        // The helper came first. Without its message, only it ran and not the program.
        if let Some(open) = gate
            && !matches!(timeout(LAST_WORDS, open.is_ready).await, Ok(Ok(())))
        {
            let said = String::from_utf8_lossy(&ended.stderr);
            let reason = format!("there is no way to the network gate: {}", said.trim());
            return Err(Self::unavailable(reason));
        }
        Ok(ended)
    }
}

impl Sandbox for ProcessSandbox {
    fn tier(&self) -> Tier {
        Tier::Process
    }

    fn credentials(&self) -> Vec<String> {
        self.credentials.names()
    }

    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        // The trial makes no requests.
        let nothing: Recorder = Arc::new(|_| Err("only a trial".into()));
        Box::pin(async {
            let ended = self
                .execute(Command::new("true"), CHECK_LIMIT, nothing, &nobody())
                .await?;
            if ended.code == 0 {
                Ok(())
            } else {
                let said = String::from_utf8_lossy(&ended.stderr);
                let reason = format!("a trial ended with {}: {}", ended.code, said.trim());
                Err(Self::unavailable(reason))
            }
        })
    }

    fn hosts(&self, _: &Command) -> Vec<String> {
        self.network.hosts()
    }

    fn run_watched(
        &self,
        command: Command,
        record: Recorder,
        watcher: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        let limit = command.timeout.unwrap_or(self.limits.timeout);
        Box::pin(async move {
            Tier::Process.admit(&command)?;
            check_secrets(&command)?;
            self.execute(command, limit, record, &watcher).await
        })
    }
}

/// For output that nobody follows.
pub(crate) fn nobody() -> Watcher {
    Arc::new(|_| {})
}

struct Running {
    /// Bubblewrap. Dropping it kills it, and the sandbox with it.
    child: Child,
    files: Files,
    gate: Option<OpenGate>,
}

/// What is needed for a way out of a sandbox that is yet to be started.
struct WayOut {
    gate: Arc<Gate>,
    helper: PathBuf,
    /// The certificate to trust.
    certificate: File,
    /// Our end of a pair of sockets, and the helper's.
    ours: UnixStream,
    inner: UnixStream,
}

/// A gate that serves a sandbox until this is dropped.
struct OpenGate {
    gate: Arc<Gate>,
    /// Answers when the way is open.
    is_ready: oneshot::Receiver<()>,
    _task: Task,
}

impl WayOut {
    fn prepare(network: &Network, record: Recorder) -> Result<Self, String> {
        let helper = network.helper.clone();
        let helper = helper.ok_or("no helper was named for the network gate")?;
        let gate = Gate::new(network, record)?;
        let files = memory(gate.certificate().as_bytes());
        let certificate = files.map_err(|error| error.to_string())?;
        let (ours, inner) = UnixStream::pair().map_err(|error| error.to_string())?;
        Ok(Self {
            gate: Arc::new(gate),
            helper,
            certificate,
            ours,
            inner,
        })
    }

    fn open(self) -> OpenGate {
        let (tell, is_ready) = oneshot::channel();
        let (gate, ours) = (Arc::clone(&self.gate), self.ours);
        let task = tokio::spawn(async move {
            if let Ok(Some(listener)) = receive(ours).await {
                let _ = tell.send(());
                gate.serve(listener).await;
            }
        });
        OpenGate {
            gate: self.gate,
            is_ready,
            _task: Task(task),
        }
    }
}

/// A file that is only in memory.
pub(crate) fn memory(content: &[u8]) -> io::Result<File> {
    let mut file = File::from(memfd_create("sandbox", MemfdFlags::CLOEXEC)?);
    file.write_all(content)?;
    file.rewind()?;
    Ok(file)
}

/// Files in memory through which bubblewrap is told what to do, and tells what it did.
pub(crate) struct Files {
    /// Not on the command line, where every user of the machine could read it.
    options: File,
    filter: File,
    status: File,
}

/// What bubblewrap said about itself.
#[derive(Default)]
struct Report {
    has_child: bool,
    /// Present only if the sandbox was complete and the program started and ended.
    code: Option<i32>,
}

impl Files {
    pub(crate) fn new(options: &[OsString], filter: &[u8]) -> io::Result<Self> {
        let mut joined = Vec::new();
        for option in options {
            let option: &OsStr = option;
            if option.as_bytes().contains(&0) {
                return Err(io::Error::other("a path or variable contains a zero byte"));
            }
            joined.extend(option.as_bytes());
            joined.push(0);
        }
        Ok(Self {
            options: memory(&joined)?,
            filter: memory(filter)?,
            status: memory(b"")?,
        })
    }

    pub(crate) fn named(&self) -> [(&'static str, &File); 3] {
        [
            ("--args", &self.options),
            ("--seccomp", &self.filter),
            ("--json-status-fd", &self.status),
        ]
    }

    /// Reads one JSON object per line. The program cannot write here: bubblewrap closes the file
    /// before it starts it.
    fn report(&self) -> Report {
        let mut text = vec![0; 4096];
        let length = self.status.read_at(&mut text, 0).unwrap_or(0);
        let mut report = Report::default();
        for line in text[..length].split(|byte| *byte == b'\n') {
            let Ok(line) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            report.has_child |= line.get("child-pid").is_some();
            if let Some(code) = line.get("exit-code").and_then(Value::as_i64) {
                report.code = i32::try_from(code).ok();
            }
        }
        report
    }
}

/// Reads everything, so that the program never waits, but keeps only the beginning.
pub(crate) async fn read(
    from: Option<impl AsyncRead + Unpin>,
    keep: usize,
    into: &mut Vec<u8>,
    has_more: &mut bool,
    live: &mut Live,
) {
    let Some(mut from) = from else { return };
    let mut buffer = vec![0; 8192];
    while let Ok(length @ 1..) = from.read(&mut buffer).await {
        let room = keep.saturating_sub(into.len()).min(length);
        into.extend(&buffer[..room]);
        *has_more |= room < length;
        live.write(&buffer[..length]);
    }
}
