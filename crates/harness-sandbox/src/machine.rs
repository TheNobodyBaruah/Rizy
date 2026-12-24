//! A small virtual machine for each program that could be hostile (FR-6.4).
//!
//! Firecracker runs the machine, and itself runs in a sandbox of bubblewrap that shows it nothing
//! but the machine's own files. No folder is shared: files are copied in before the program starts
//! and copied back after it has ended. Everything that comes out of the machine is distrusted.

use crate::{
    BoxFuture, Command, Ended, Gate, Limits, ProcessSandbox, Recorder, Sandbox, SandboxError, Tier,
    Watcher,
    credentials::{self, Live},
    frame::{
        CONTROL, END, ERR, FAILED, FILES, GATE, GONE, INPUT, JOB, LONGEST, OUT, STARTED, head,
        pack, read_head,
    },
    gate::{Door, Task},
    grants::{self, Shown},
    process::{
        self, Files, STANDARD_ENV, TRUSTED, check_secrets, memory, network_env, read, share,
    },
    syscalls,
    way_out::PORT,
};
use aws_lc_rs::digest;
use serde_json::json;
use std::{
    collections::HashMap,
    ffi::OsString,
    fmt::Write as _,
    fs::File,
    io::{self, Read},
    os::{
        fd::{AsRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixListener,
    process::{Child, Command as Process},
    sync::Semaphore,
    time::{Instant, timeout, timeout_at},
};

/// The first program in each machine, which the build script made.
const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest"));

/// How long a machine may take to start, or an empty one altogether.
const START_LIMIT: Duration = Duration::from_secs(20);

/// How long copying the results back may take. The program's own time does not count here, so that
/// this is not cut off halfway.
const RETURN_LIMIT: Duration = Duration::from_secs(60);

/// Machines at the same time. Each can use as much memory as a program may.
const MACHINES: usize = 2;

/// What Firecracker needs besides the memory of its machine.
const OVERHEAD: u64 = 256 << 20;

/// Bytes of names of removed files.
const MOST_NAMES: usize = 4 << 20;

/// Bytes kept of what Firecracker says about itself.
const LOG: usize = 8192;

/// A file that must have exactly this content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineFile {
    /// Where it is.
    pub path: PathBuf,
    /// Its SHA-256 checksum, in lowercase hexadecimal digits.
    pub sha256: String,
}

/// What virtual machines are made of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineFiles {
    /// The program that runs them.
    pub firecracker: MachineFile,
    /// The Linux kernel in them.
    pub kernel: MachineFile,
    /// The programs in them, as a squashfs image.
    pub system: MachineFile,
}

impl MachineFiles {
    /// The files that `scripts/vm-files.sh` puts into a folder.
    #[must_use]
    pub fn in_folder(folder: &Path) -> Self {
        // The script reads the same list.
        let known = include_str!("../machine-files.txt").lines();
        let known: HashMap<_, _> = known
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                Some((words.next()?, words.next()?))
            })
            .collect();
        let file = |name: &str| MachineFile {
            path: folder.join(name),
            sha256: known.get(name).copied().unwrap_or_default().into(),
        };
        Self {
            firecracker: file("firecracker"),
            kernel: file("kernel"),
            system: file("system"),
        }
    }
}

/// What tells whether a file was changed since it was checked.
type Identity = (u64, u64, u64, i64, i64);

/// Runs each program in a virtual machine of its own, for code that could be hostile.
#[derive(Debug)]
pub struct MicroVm {
    /// The sandbox for Firecracker. Its limits and its network also apply to the programs in the
    /// machines, but its credentials do not: those stay outside.
    pub outer: ProcessSandbox,
    /// What the machines are made of.
    pub files: MachineFiles,
    /// Bytes of files that may be copied into a machine, and as many back.
    pub copied: usize,
    checked: Mutex<HashMap<PathBuf, Identity>>,
    room: Semaphore,
}

impl MicroVm {
    /// Machines made of `files`, within `outer`.
    #[must_use]
    pub fn new(outer: ProcessSandbox, files: MachineFiles) -> Self {
        Self {
            outer,
            files,
            copied: 256 << 20,
            checked: Mutex::default(),
            room: Semaphore::new(MACHINES),
        }
    }

    fn unavailable(reason: impl Into<String>) -> SandboxError {
        SandboxError::Unavailable {
            tier: Tier::MicroVm,
            reason: reason.into(),
        }
    }

    fn lost(reason: impl Into<String>) -> SandboxError {
        SandboxError::Lost {
            tier: Tier::MicroVm,
            reason: reason.into(),
        }
    }

    /// Opens a file if its content is right. What was opened is what is used.
    fn open(&self, wanted: &MachineFile) -> Result<File, String> {
        let name = wanted.path.display();
        let failed = |error: io::Error| format!("{name}: {error}");
        let mut file = File::open(&wanted.path).map_err(failed)?;
        let about = file.metadata().map_err(failed)?;
        let identity = (
            about.dev(),
            about.ino(),
            about.size(),
            // Nobody but the system's administrator can set this back.
            about.ctime(),
            about.ctime_nsec(),
        );
        let checked = || self.checked.lock().unwrap_or_else(PoisonError::into_inner);
        if checked().get(&wanted.path) == Some(&identity) {
            return Ok(file);
        }
        let mut sum = digest::Context::new(&digest::SHA256);
        let mut buffer = vec![0; 1 << 20];
        while let length @ 1.. = file.read(&mut buffer).map_err(failed)? {
            sum.update(&buffer[..length]);
        }
        let mut found = String::new();
        for byte in sum.finish().as_ref() {
            let _ = write!(found, "{byte:02x}");
        }
        if found != wanted.sha256 {
            return Err(format!("{name} is not the expected file"));
        }
        // Times are not exact: another change in the same moment would not show.
        let now = SystemTime::now().duration_since(UNIX_EPOCH);
        if now.is_ok_and(|now| about.ctime().saturating_add(2) < now.as_secs().cast_signed()) {
            checked().insert(wanted.path.clone(), identity);
        }
        Ok(file)
    }

    /// The sandbox in which files are read and written for a machine. It shows and protects the
    /// same as for a program that is trusted.
    async fn courier(&self, output: usize) -> ProcessSandbox {
        let mut courier = ProcessSandbox::new(&self.outer.home);
        courier.program.clone_from(&self.outer.program);
        courier.cgroups = Some(self.outer.uses_cgroups().await);
        courier.limits = Limits {
            output,
            ..self.outer.limits
        };
        courier
    }

    /// Puts everything that the program may use into an archive.
    async fn collect(
        &self,
        command: &Command,
        shown: &Shown,
        limit: Duration,
    ) -> Result<Vec<u8>, SandboxError> {
        if shown.grants.is_empty() {
            return Ok(Vec::new());
        }
        let mut tar = Command::new("tar");
        // The user of the same number runs the program in the machine.
        let options = "--create --numeric-owner --owner=1000 --group=1000 --ignore-failed-read \
                       --directory=/ --file=- --";
        tar.args = options.split_whitespace().map(String::from).collect();
        for (path, _) in &shown.grants {
            let path = path.strip_prefix("/").unwrap_or(path);
            let path = path.to_str().ok_or_else(|| {
                let reason = format!("{} has a name that is not text", path.display());
                SandboxError::Refused { reason }
            })?;
            tar.args.push(path.into());
        }
        tar.reads = [&command.reads[..], &command.writes].concat();
        let courier = self.courier(self.copied).await;
        let ended = courier
            .execute(tar, limit, nobody(), &process::nobody())
            .await?;
        if ended.timed_out {
            return Err(Self::unavailable(
                "there was no time left to copy its files",
            ));
        }
        if ended.truncated {
            let most = self.copied >> 20;
            let reason = format!("the files it may use are larger than {most} MB together");
            return Err(SandboxError::Refused { reason });
        }
        // 1 is for a file that changed meanwhile.
        if ended.code > 1 {
            let said = String::from_utf8_lossy(&ended.stderr);
            let reason = format!("its files cannot be copied: {}", said.trim());
            return Err(Self::unavailable(reason));
        }
        Ok(ended.stdout)
    }

    /// Applies what the program did to its files. Whatever the machine sent, this can change only
    /// what a trusted program with the same command could.
    async fn bring_back(&self, command: &Command, back: Back) -> Result<(), SandboxError> {
        let courier = self.courier(LOG).await;
        let deadline = Instant::now() + RETURN_LIMIT;
        let is_file = command.writes.iter().any(|path| path.is_file());
        let mut remove = Command::new("xargs");
        // Not with all that is in a folder: something there may be new, and not known to the program.
        remove.args = ["--null", "rm", "--dir", "--force", "--"]
            .map(String::from)
            .to_vec();
        remove.stdin = back.gone;
        let mut unpack = Command::new("tar");
        let options = "--extract --preserve-permissions --no-same-owner --delay-directory-restore \
                       --directory=/ --file=-";
        unpack.args = options.split_whitespace().map(String::from).collect();
        if is_file {
            // A single file that was granted can be written, but not replaced.
            unpack.args.push("--overwrite".into());
        }
        unpack.stdin = back.files;
        // Both are tried, so that as much as possible of the program's work arrives.
        let mut problem = None;
        for mut step in [remove, unpack] {
            if step.stdin.is_empty() {
                continue;
            }
            step.reads.clone_from(&command.reads);
            step.writes.clone_from(&command.writes);
            let limit = deadline.saturating_duration_since(Instant::now());
            let ended = courier
                .execute(step, limit, nobody(), &process::nobody())
                .await;
            let reason = match ended {
                Ok(ended) if ended.code == 0 => continue,
                Ok(ended) => String::from_utf8_lossy(&ended.stderr).trim().to_owned(),
                Err(error) => error.to_string(),
            };
            problem.get_or_insert(reason);
        }
        match problem {
            None => Ok(()),
            Some(reason) => {
                let reason = format!("its changes could not all be copied back: {reason}");
                Err(Self::lost(reason))
            }
        }
    }

    /// What the machine's first program is told.
    pub(crate) fn job(
        &self,
        command: &Command,
        shown: &Shown,
        gate: Option<&Gate>,
        files: usize,
    ) -> Vec<u8> {
        let text = |text: &str| text.as_bytes().to_vec();
        let path = |path: &PathBuf| path.as_os_str().as_bytes().to_vec();
        let granted = |wanted: bool| {
            let grants = shown.grants.iter();
            let grants = grants.filter(|(_, writable)| *writable == wanted);
            grants.map(|(name, _)| path(name)).collect()
        };
        let mut env = STANDARD_ENV
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .to_vec();
        env.extend(command.env.clone());
        env.extend(gate.map(network_env).unwrap_or_default());
        let env = env
            .iter()
            .flat_map(|(name, value)| [text(name), text(value)]);
        let gate = gate.map(|gate| [gate.certificate(), TRUSTED, &PORT.to_string()].map(text));
        // Files can be granted inside of `/tmp`, which must then have room for them as well.
        let scratch = self.outer.limits.scratch + u64::try_from(files).unwrap_or(u64::MAX / 2);
        pack(&vec![
            vec![text(&command.program)],
            command.args.iter().map(|one| text(one)).collect(),
            env.collect(),
            vec![path(&shown.folder)],
            granted(false),
            granted(true),
            shown.fixed.iter().map(path).collect(),
            gate.map(Vec::from).unwrap_or_default(),
            [self.outer.limits.processes.into(), scratch]
                .map(|number: u64| text(&number.to_string()))
                .to_vec(),
        ])
    }

    /// Starts Firecracker with a machine that calls the sockets in `folder`.
    async fn boot(&self, folder: &Path, memory_limit: u64) -> Result<Child, String> {
        let said = |error: io::Error| error.to_string();
        let open = |file: &MachineFile| self.open(file);
        // This reads the files completely, but only the first time.
        let (firecracker, kernel, system) = (
            open(&self.files.firecracker)?,
            open(&self.files.kernel)?,
            open(&self.files.system)?,
        );
        let memory_size = memory_limit >> 20;
        let processors = std::thread::available_parallelism().map_or(1, |all| all.get().min(2));
        let config = json!({
            "boot-source": {
                "kernel_image_path": "/kernel",
                "initrd_path": "/first",
                "boot_args": "quiet 8250.nr_uarts=0 reboot=k panic=1 nomodule",
            },
            "drives": [{
                "drive_id": "system",
                "path_on_host": "/system",
                "is_root_device": false,
                "is_read_only": true,
            }],
            "machine-config": { "vcpu_count": processors, "mem_size_mib": memory_size },
            "vsock": { "guest_cid": 3, "uds_path": "/sockets/v" },
        });
        let config = memory(config.to_string().as_bytes()).map_err(said)?;
        let first = memory(&first_files()).map_err(said)?;

        let mut options = Vec::<OsString>::new();
        let mut add = |parts: &[&str]| options.extend(parts.iter().map(OsString::from));
        add(&["--unshare-all", "--unshare-user", "--disable-userns"]);
        add(&["--die-with-parent", "--new-session", "--cap-drop", "ALL"]);
        add(&["--hostname", "sandbox", "--clearenv"]);
        for (file, place) in [
            (&firecracker, "/firecracker"),
            (&kernel, "/kernel"),
            (&system, "/system"),
        ] {
            add(&["--ro-bind-fd", &file.as_raw_fd().to_string(), place]);
        }
        for (file, place) in [(&config, "/config"), (&first, "/first")] {
            add(&["--ro-bind-data", &file.as_raw_fd().to_string(), place]);
        }
        let sockets = folder.to_str().ok_or("the folder for temporary files")?;
        add(&["--bind", sockets, "/sockets"]);
        add(&["--proc", "/proc", "--dev", "/dev"]);
        add(&["--dev-bind", "/dev/kvm", "/dev/kvm"]);
        add(&["--remount-ro", "/"]);
        let filter = syscalls::filter(false).ok_or("this kind of processor is not supported")?;
        let files = Files::new(&options, &filter).map_err(said)?;

        let has_cgroups = self.outer.uses_cgroups().await;
        let most = memory_limit.saturating_add(OVERHEAD);
        let mut process = if has_cgroups {
            let mut process = self.outer.systemd(most);
            process.arg("/usr/bin/prlimit");
            process
        } else {
            let mut process = Process::new("/usr/bin/prlimit");
            process.env_clear().kill_on_drop(true);
            process.arg(format!("--as={most}"));
            process
        };
        process.args(["--core=0", "--"]).arg(&self.outer.program);
        for (option, file) in files.named() {
            process.arg(option).arg(file.as_raw_fd().to_string());
        }
        process.args(["--", "/firecracker", "--no-api"]);
        process.args(["--config-file", "/config"]);
        process.stdin(Stdio::null()).stdout(Stdio::piped());
        process.stderr(Stdio::piped());
        let own = [&firecracker, &kernel, &system, &config, &first].map(AsRawFd::as_raw_fd);
        let named = files.named().map(|(_, file)| file.as_raw_fd());
        let shared: Vec<RawFd> = own.into_iter().chain(named).collect();
        // SAFETY: all of them are open until the end of this function.
        unsafe { share(&mut process, shared) };
        let program = self.outer.program.display();
        let started = process.spawn();
        started.map_err(|error| format!("{program} cannot be started: {error}"))
    }

    async fn execute(
        &self,
        command: Command,
        limit: Duration,
        record: Recorder,
        watcher: &Watcher,
    ) -> Result<Ended, SandboxError> {
        let refused = |reason| SandboxError::Refused { reason };
        let memory = self.outer.limits.memory_for(&command)?;
        let network = self.outer.network.only(&command.hosts).map_err(refused)?;
        // The time that it waits for others is not its own.
        let _place = self.room.acquire().await;
        let deadline = Instant::now() + limit;
        let (asked, home) = (command.clone(), self.outer.home.clone());
        let shown = tokio::task::spawn_blocking(move || grants::show(&asked, &home)).await;
        let shown = shown.map_err(|error| Self::unavailable(error.to_string()))?;
        let shown = shown.map_err(refused)?;
        let archive = self.collect(&command, &shown, limit).await?;

        let folder = TempDir::with_prefix("rizy-").map_err(|e| Self::unavailable(e.to_string()))?;
        let listen = |port: u32| {
            let place = folder.path().join(format!("v_{port}"));
            UnixListener::bind(&place).map_err(|error| {
                let place = place.display();
                Self::unavailable(format!("the socket {place}: {error}"))
            })
        };
        let control = listen(CONTROL)?;
        let gate = if network.is_open() {
            let gate = Gate::new(&network, record).map_err(Self::unavailable)?;
            let gate = Arc::new(gate);
            let door = Door::Machine(listen(GATE)?);
            let task = tokio::spawn(Arc::clone(&gate).attend(door));
            Some((gate, Task(task)))
        } else {
            None
        };
        let own_gate = gate.as_ref().map(|(gate, _)| &**gate);
        let job = self.job(&command, &shown, own_gate, archive.len());

        let mut machine = self
            .boot(folder.path(), memory)
            .await
            .map_err(Self::unavailable)?;
        let mut log = Log::of(&mut machine);
        let start = deadline.min(Instant::now() + START_LIMIT);
        let called = tokio::select! {
            called = timeout_at(start, control.accept()) => called,
            // It ended, and says why.
            _ = machine.wait() => return Err(Self::unavailable(log.reason().await)),
        };
        let Ok(Ok((stream, _))) = called else {
            let _ = machine.kill().await;
            let reason = format!("it did not start in time: {}", log.reason().await);
            return Err(Self::unavailable(reason));
        };
        // Only the machine's first program can call before the other one runs. After that, nobody.
        drop(control);

        let gate_values = own_gate.iter().flat_map(|gate| gate.values());
        let values: Vec<_> = gate_values.map(<[u8]>::to_vec).collect();
        let mut heard = Heard::new(watcher, &values);
        let talk = converse(
            stream,
            Orders {
                job: &job,
                files: &archive,
                input: &command.stdin,
                keep: self.outer.limits.output,
                most: self.copied,
            },
            &mut heard,
        );
        let result = timeout_at(deadline, talk).await;
        // Whatever still runs in there is of no use any more.
        let _ = machine.kill().await;
        heard.live.iter_mut().for_each(Live::finish);
        let mut ended = heard.ended;
        for text in [&mut ended.stdout, &mut ended.stderr] {
            for value in own_gate.iter().flat_map(|gate| gate.values()) {
                credentials::remove(text, value);
            }
        }
        match result {
            Err(_) if heard.started => {
                (ended.code, ended.timed_out) = (137, true);
                Ok(ended)
            }
            Err(_) => Err(Self::unavailable("it was not ready in time")),
            Ok(Err(reason)) if heard.started => Err(Self::lost(reason)),
            Ok(Err(reason)) => Err(Self::unavailable(reason)),
            Ok(Ok(back)) => {
                self.bring_back(&command, back).await?;
                Ok(ended)
            }
        }
    }
}

impl Sandbox for MicroVm {
    fn tier(&self) -> Tier {
        Tier::MicroVm
    }

    fn check(&self) -> BoxFuture<'_, Result<(), SandboxError>> {
        Box::pin(async {
            let nobody_follows = process::nobody();
            let ended = self.execute(Command::new("true"), START_LIMIT, nobody(), &nobody_follows);
            match ended.await?.code {
                0 => Ok(()),
                code => Err(Self::unavailable(format!("a trial ended with {code}"))),
            }
        })
    }

    /// Those that it asks for. If one of them is not allowed, it does not run at all.
    fn hosts(&self, command: &Command) -> Vec<String> {
        command.hosts.clone()
    }

    fn run_watched(
        &self,
        command: Command,
        record: Recorder,
        watcher: Watcher,
    ) -> BoxFuture<'_, Result<Ended, SandboxError>> {
        let limit = command.timeout.unwrap_or(self.outer.limits.timeout);
        Box::pin(async move {
            Tier::MicroVm.admit(&command)?;
            check_secrets(&command)?;
            self.execute(command, limit, record, &watcher).await
        })
    }
}

/// For programs that make no requests.
fn nobody() -> Recorder {
    Arc::new(|_| Err("this program makes no requests".into()))
}

/// What Firecracker says about itself.
struct Log(tokio::task::JoinHandle<Vec<u8>>);

impl Log {
    fn of(machine: &mut Child) -> Self {
        let (stdout, stderr) = (machine.stdout.take(), machine.stderr.take());
        Self(tokio::spawn(async move {
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let (mut more_out, mut more_err) = (false, false);
            let nobody = process::nobody();
            let (mut live_out, mut live_err) = (Live::new(&nobody, &[]), Live::new(&nobody, &[]));
            tokio::join!(
                read(stdout, LOG, &mut out, &mut more_out, &mut live_out),
                read(stderr, LOG, &mut err, &mut more_err, &mut live_err),
            );
            out.extend(err);
            out
        }))
    }

    /// Only of use after it has ended.
    async fn reason(&mut self) -> String {
        let said = timeout(Duration::from_secs(2), &mut self.0).await;
        let said = said.ok().and_then(Result::ok).unwrap_or_default();
        let said = String::from_utf8_lossy(&said);
        match said.trim() {
            "" => "Firecracker did not say why".into(),
            said => said.into(),
        }
    }
}

/// What goes into a machine.
struct Orders<'a> {
    job: &'a [u8],
    files: &'a [u8],
    input: &'a [u8],
    /// Bytes kept of the program's output, and as many of its errors.
    keep: usize,
    /// Bytes of files that may come back.
    most: usize,
}

/// What came out of it so far.
struct Heard {
    started: bool,
    ended: Ended,
    /// Follows the program's output and its errors.
    live: [Live; 2],
}

impl Heard {
    /// Nothing yet. `values` are kept from the watcher.
    fn new(watcher: &Watcher, values: &[Vec<u8>]) -> Self {
        Self {
            started: false,
            ended: Ended::default(),
            live: [Live::new(watcher, values), Live::new(watcher, values)],
        }
    }
}

/// The changes that a program made.
#[derive(Debug, Default, PartialEq, Eq)]
struct Back {
    /// Names of what it removed, each followed by a zero byte.
    gone: Vec<u8>,
    /// An archive of what it made or changed.
    files: Vec<u8>,
}

/// Tells a machine what to do and listens until the program has ended.
async fn converse(
    stream: impl AsyncRead + AsyncWrite,
    orders: Orders<'_>,
    heard: &mut Heard,
) -> Result<Back, String> {
    let (from, mut to) = tokio::io::split(stream);
    let tell = async {
        send(&mut to, JOB, orders.job).await?;
        for (kind, content) in [(FILES, orders.files), (INPUT, orders.input)] {
            for part in content.chunks(LONGEST) {
                send(&mut to, kind, part).await?;
            }
            send(&mut to, kind, b"").await?;
        }
        io::Result::Ok(())
    };
    let hear = hear(from, orders.keep, orders.most, heard);
    tokio::pin!(tell, hear);
    tokio::select! {
        biased;
        // The program need not read all of its input before it ends.
        back = &mut hear => back,
        // If the machine is gone, the other side says so.
        _ = &mut tell => hear.await,
    }
}

async fn send(to: &mut (impl AsyncWrite + Unpin), kind: u8, content: &[u8]) -> io::Result<()> {
    to.write_all(&head(kind, content.len())).await?;
    to.write_all(content).await?;
    to.flush().await
}

/// Nothing in here trusts the machine: not the order of its messages, nor their number or length.
async fn hear(
    mut from: impl AsyncRead + Unpin,
    keep: usize,
    most: usize,
    heard: &mut Heard,
) -> Result<Back, String> {
    let gone = |error: io::Error| format!("the virtual machine is gone: {error}");
    let mut back = Back::default();
    let mut is_complete = false;
    loop {
        let mut start = [0; 5];
        from.read_exact(&mut start).await.map_err(gone)?;
        let (kind, length) = read_head(start);
        if length > LONGEST {
            return Err("the virtual machine sent a message that is too long".into());
        }
        let mut part = vec![0; length];
        from.read_exact(&mut part).await.map_err(gone)?;
        let add = |to: &mut Vec<u8>, most: usize, what: &str| {
            if to.len() + part.len() > most {
                return Err(format!("the program {what}, which is too much"));
            }
            to.extend(&part);
            Ok(())
        };
        match (kind, heard.started) {
            (FAILED, _) => return Err(String::from_utf8_lossy(&part).into_owned()),
            (STARTED, false) => heard.started = true,
            (OUT | ERR, true) => {
                let [out, err] = &mut heard.live;
                let (text, live) = match kind {
                    OUT => (&mut heard.ended.stdout, out),
                    _ => (&mut heard.ended.stderr, err),
                };
                live.write(&part);
                let room = keep.saturating_sub(text.len()).min(part.len());
                text.extend(&part[..room]);
                heard.ended.truncated |= room < part.len();
            }
            (GONE, true) => add(&mut back.gone, MOST_NAMES, "removed files with long names")?,
            (FILES, true) if part.is_empty() => is_complete = true,
            (FILES, true) => {
                let what = format!("changed more than {} MB of files", most >> 20);
                add(&mut back.files, most, &what)?;
            }
            (END, true) if is_complete => {
                let code = <[u8; 4]>::try_from(&part[..]);
                let code = code.map_err(|_| "the virtual machine sent no exit code")?;
                heard.ended.code = i32::from_le_bytes(code);
                return Ok(back);
            }
            _ => return Err("the virtual machine sent something unexpected".into()),
        }
    }
}

/// The files that a machine starts with, as the archive that a kernel unpacks into its memory. The
/// format is called "newc".
fn first_files() -> Vec<u8> {
    let mut archive = Vec::with_capacity(GUEST.len() + 1024);
    let mut add = |name: &str, mode: u32, (major, minor): (u32, u32), content: &[u8]| {
        let number = u32::try_from(archive.len()).unwrap_or(u32::MAX);
        let length = |length: usize| u32::try_from(length).unwrap_or(u32::MAX);
        let mut start = String::from("070701");
        let sizes = [length(content.len()), length(name.len() + 1)];
        for field in [
            number, mode, 0, 0, 1, 0, sizes[0], 0, 0, major, minor, sizes[1], 0,
        ] {
            let _ = write!(start, "{field:08X}");
        }
        start.push_str(name);
        start.push('\0');
        for part in [start.as_bytes(), content] {
            archive.extend(part);
            archive.resize(archive.len().next_multiple_of(4), 0);
        }
    };
    add("dev", 0o040_755, (0, 0), b"");
    add("dev/console", 0o020_600, (5, 1), b"");
    add("dev/null", 0o020_666, (1, 3), b"");
    add("init", 0o100_755, (0, 0), GUEST);
    add("TRAILER!!!", 0, (0, 0), b"");
    archive
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// Lets a pretended machine send these messages, and returns what is made of them.
    async fn hear_all(messages: &[(u8, &[u8])]) -> (Result<Back, String>, Heard) {
        let sent: Vec<u8> = messages
            .iter()
            .flat_map(|(kind, content)| [&head(*kind, content.len())[..], content].concat())
            .collect();
        let mut heard = Heard::new(&process::nobody(), &[]);
        let back = hear(&sent[..], 10, 10, &mut heard).await;
        (back, heard)
    }

    #[tokio::test]
    async fn an_ending_needs_a_beginning_and_all_files() {
        let start = (STARTED, &b""[..]);
        let (files, end) = ((FILES, &b""[..]), (END, &[3, 0, 0, 0][..]));
        let (back, heard) = hear_all(&[start, (OUT, b"hi"), (GONE, b"a\0"), files, end]).await;
        let gone = Back {
            gone: b"a\0".to_vec(),
            files: Vec::new(),
        };
        assert_eq!(back.unwrap(), gone);
        assert_eq!((heard.ended.code, &heard.ended.stdout[..]), (3, &b"hi"[..]));
        for wrong in [
            &[][..],
            &[end],
            &[files, end],
            &[start],
            &[start, end],
            &[start, files],
            &[start, files, (END, b"")],
            &[start, start],
            &[(OUT, b"early"), start, files, end],
            &[start, (FAILED, b"late")],
            &[start, (JOB, b"")],
            &[start, (99, b"")],
        ] {
            assert!(hear_all(wrong).await.0.is_err(), "{wrong:?}");
        }
    }

    #[tokio::test]
    async fn a_machine_cannot_fill_the_memory_outside() {
        let start = (STARTED, &b""[..]);
        let long = vec![0; LONGEST + 1];
        let (back, _) = hear_all(&[start, (OUT, &long)]).await;
        assert!(back.unwrap_err().contains("too long"));
        let half = (FILES, &b"sixsix"[..]);
        let (back, _) = hear_all(&[start, half, half]).await;
        assert!(back.unwrap_err().contains("too much"));
        let (_, heard) = hear_all(&[start, (OUT, b"sixsix"), (OUT, b"sixsix")]).await;
        assert_eq!(heard.ended.stdout, b"sixsixsixs");
        assert!(heard.ended.truncated);
        // The head alone already claims 4 GB.
        let mut heard = Heard::new(&process::nobody(), &[]);
        let claims = [STARTED, 0, 0, 0, 0, OUT, 255, 255, 255, 255];
        let back = hear(&claims[..], 10, 10, &mut heard).await;
        assert!(back.unwrap_err().contains("too long"));
    }

    #[tokio::test]
    async fn the_reason_for_not_starting_is_passed_on() {
        let (back, heard) = hear_all(&[(FAILED, b"no disk")]).await;
        assert_eq!(back, Err("no disk".into()));
        assert!(!heard.started);
    }

    /// A program that ends early must not leave Rizy waiting to hand over the rest of its input.
    #[tokio::test]
    async fn input_that_nobody_reads_holds_nothing_up() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        let input = vec![0; 1 << 20];
        let orders = Orders {
            job: b"job",
            files: b"files",
            input: &input,
            keep: 10,
            most: 10,
        };
        let machine = async {
            let mut start = [0; 5 + 3 + 5 + 5 + 5];
            theirs.read_exact(&mut start).await.unwrap();
            let expected = [
                &head(JOB, 3)[..],
                b"job",
                &head(FILES, 5),
                b"files",
                &head(FILES, 0),
            ];
            assert_eq!(start[..], expected.concat());
            for (kind, content) in [(STARTED, &b""[..]), (FILES, b""), (END, &[0; 4])] {
                send(&mut theirs, kind, content).await.unwrap();
            }
            // It stays connected but reads no more.
            std::future::pending::<()>().await;
        };
        let mut heard = Heard::new(&process::nobody(), &[]);
        let talk = timeout(Duration::from_secs(10), converse(ours, orders, &mut heard));
        let back = tokio::select! {
            back = talk => back,
            () = machine => unreachable!(),
        };
        assert_eq!(back.unwrap(), Ok(Back::default()));
    }

    /// A project with something private in it, and a machine for its files.
    fn project(home: &Path) -> (MicroVm, Command) {
        let folder = home.join("project");
        for inner in [".git/hooks", "old/deep"] {
            std::fs::create_dir_all(folder.join(inner)).unwrap();
        }
        for (name, content) in [
            ("data", "1"),
            (".env", "private"),
            (".git/config", "git"),
            (".git/hooks/pre-commit", "hook"),
            ("old/deep/file", "1"),
        ] {
            std::fs::write(folder.join(name), content).unwrap();
        }
        std::fs::write(home.join("outside"), "outside").unwrap();
        let mut outer = ProcessSandbox::new(home);
        outer.cgroups = Some(false);
        let mut command = Command::new("true");
        command.writes = vec![folder];
        let files = MachineFiles::in_folder(home);
        (MicroVm::new(outer, files), command)
    }

    /// Runs tar outside of any sandbox, to play the machine's part.
    fn tar(folder: &Path, options: &[&str], input: &[u8]) -> Vec<u8> {
        use std::io::Write as _;
        let mut tar = std::process::Command::new("tar");
        tar.arg("--directory").arg(folder).args(options);
        tar.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut tar = tar.stderr(Stdio::null()).spawn().unwrap();
        tar.stdin.take().unwrap().write_all(input).unwrap();
        tar.wait_with_output().unwrap().stdout
    }

    /// Like the other tests with bubblewrap, this one fails where that does not work.
    #[tokio::test]
    async fn private_files_do_not_go_into_a_machine() {
        let home = tempfile::tempdir().unwrap();
        let (machine, command) = project(home.path());
        let shown = grants::show(&command, home.path()).unwrap();
        let limit = Duration::from_secs(20);
        let archive = machine.collect(&command, &shown, limit).await.unwrap();
        let holds = |text: &[u8]| archive.windows(text.len()).any(|part| part == text);
        assert!(holds(b"project/data") && holds(b"git/config"));
        for private in ["private", "hook\0", "pre-commit", "outside"] {
            assert!(!holds(private.as_bytes()), "{private}");
        }
        let fixed = [".env", ".git", ".git/hooks"].map(|name| command.writes[0].join(name));
        assert_eq!(shown.fixed, fixed);

        let mut small = project(home.path()).0;
        small.copied = 100;
        let refused = small.collect(&command, &shown, limit).await;
        assert!(
            matches!(refused, Err(SandboxError::Refused { .. })),
            "{refused:?}"
        );
    }

    /// What a machine sends if the folder `old` was removed: what is inside comes first.
    fn old(folder: &Path) -> Vec<u8> {
        let names = ["old/deep/file", "old/deep", "old"].map(|name| folder.join(name));
        let names = names.map(|name| format!("{}\0", name.display()));
        names.concat().into_bytes()
    }

    #[tokio::test]
    async fn a_file_that_the_program_never_saw_is_not_removed() {
        let home = tempfile::tempdir().unwrap();
        let (machine, command) = project(home.path());
        let folder = &command.writes[0];
        // Saved by the user while the program ran.
        std::fs::write(folder.join("old/deep/new"), "work").unwrap();
        let back = Back {
            gone: old(folder),
            files: Vec::new(),
        };
        let done = machine.bring_back(&command, back).await;
        let kept = std::fs::read_to_string(folder.join("old/deep/new"));
        assert_eq!(kept.unwrap(), "work");
        assert!(!folder.join("old/deep/file").exists());
        assert!(matches!(done, Err(SandboxError::Lost { .. })), "{done:?}");
    }

    #[tokio::test]
    async fn changes_come_back_from_a_machine() {
        let home = tempfile::tempdir().unwrap();
        let (machine, command) = project(home.path());
        let folder = &command.writes[0];
        let relative = folder.strip_prefix("/").unwrap();
        let made = tempfile::tempdir().unwrap();
        let there = made.path().join(relative);
        std::fs::create_dir_all(there.join("new")).unwrap();
        for name in ["data", "new/file"] {
            std::fs::write(there.join(name), "2").unwrap();
        }
        let names = ["data", "new", "new/file"].map(|name| relative.join(name));
        let mut options = vec!["--create", "--no-recursion"];
        options.extend(names.iter().map(|name| name.to_str().unwrap()));
        let back = Back {
            gone: old(folder),
            files: tar(made.path(), &options, b""),
        };
        machine.bring_back(&command, back).await.unwrap();
        for name in ["data", "new/file"] {
            assert_eq!(std::fs::read_to_string(folder.join(name)).unwrap(), "2");
        }
        assert!(!folder.join("old").exists());
        let kept = std::fs::read_to_string(folder.join(".env")).unwrap();
        assert_eq!(kept, "private");

        // A single file can only be written in place.
        let mut command = Command::new("true");
        command.writes = vec![folder.join("data")];
        std::fs::write(there.join("data"), "3").unwrap();
        let name = relative.join("data");
        let files = tar(made.path(), &["--create", name.to_str().unwrap()], b"");
        let back = Back {
            gone: Vec::new(),
            files,
        };
        machine.bring_back(&command, back).await.unwrap();
        assert_eq!(std::fs::read_to_string(folder.join("data")).unwrap(), "3");
    }

    /// A program that has taken over its machine can send whatever it likes.
    #[tokio::test]
    async fn a_hostile_answer_changes_nothing_that_is_protected() {
        let home = tempfile::tempdir().unwrap();
        let (machine, command) = project(home.path());
        let folder = &command.writes[0];
        let made = tempfile::tempdir().unwrap();
        std::fs::write(made.path().join("evil"), "evil").unwrap();
        // That it works at all, or else the refusals below would mean nothing.
        let honest = Back {
            gone: old(folder),
            files: Vec::new(),
        };
        machine.bring_back(&command, honest).await.unwrap();
        for target in [
            home.path().join("outside"),
            folder.join("../outside"),
            folder.join(".env"),
            folder.join(".git/config"),
            folder.join(".git/hooks/pre-commit"),
            "/usr/bin/evil".into(),
        ] {
            let target = target.to_str().unwrap();
            let rename = format!("--transform=s|^evil$|{target}|");
            let options = ["--create", "--absolute-names", &rename, "evil"];
            let files = tar(made.path(), &options, b"");
            let holds = files
                .windows(target.len())
                .any(|part| part == target.as_bytes());
            assert!(holds, "{target}");
            let gone = Back {
                gone: format!("{target}\0").into_bytes(),
                files: Vec::new(),
            };
            let changed = Back {
                gone: Vec::new(),
                files,
            };
            // Something outside may simply not be there for it, which is no error.
            let _ = machine.bring_back(&command, gone).await;
            let done = machine.bring_back(&command, changed).await;
            if target.contains("project/.") && !target.contains("..") {
                let is_noticed = matches!(done, Err(SandboxError::Lost { .. }));
                assert!(is_noticed, "{target}: {done:?}");
            }
        }
        assert!(!Path::new("/usr/bin/evil").exists());
        let content = |path: PathBuf| std::fs::read_to_string(path).unwrap();
        assert_eq!(content(home.path().join("outside")), "outside");
        assert_eq!(content(folder.join(".env")), "private");
        assert_eq!(content(folder.join(".git/config")), "git");
        assert_eq!(content(folder.join(".git/hooks/pre-commit")), "hook");
    }

    #[test]
    fn only_the_right_files_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("kernel");
        std::fs::write(&path, "abc").unwrap();
        let right = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let file = MachineFile {
            path: path.clone(),
            sha256: right.into(),
        };
        let machine = MicroVm::new(
            ProcessSandbox::new(dir.path()),
            MachineFiles::in_folder(dir.path()),
        );
        machine.open(&file).unwrap();
        machine.open(&file).unwrap();
        // Of the same length, so that only the content or the times tell.
        std::fs::write(&path, "abd").unwrap();
        assert!(
            machine
                .open(&file)
                .unwrap_err()
                .contains("not the expected")
        );
        std::fs::remove_file(&path).unwrap();
        assert!(machine.open(&file).is_err());
        for file in [
            &machine.files.firecracker,
            &machine.files.kernel,
            &machine.files.system,
        ] {
            assert_eq!(file.sha256.len(), 64, "{file:?}");
        }
    }

    #[test]
    fn a_machine_starts_with_nothing_but_its_first_program() {
        let archive = first_files();
        assert_eq!(archive.len() % 4, 0);
        assert!(GUEST.starts_with(b"\x7fELF"));
        // Without an interpreter, which would be a library that is not there.
        let interpreter = b"/ld-linux";
        assert!(
            !GUEST
                .windows(interpreter.len())
                .any(|part| part == interpreter)
        );
        let count = archive.windows(6).filter(|part| part == b"070701").count();
        assert_eq!(count, 5);
    }
}
