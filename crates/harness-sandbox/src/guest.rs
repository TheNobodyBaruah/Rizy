//! The first program in a virtual machine, which starts the one that does the work (FR-6.4).
//!
//! The build script compiles this file on its own, for a machine that has nothing but this program
//! until it has set itself up. So it uses only the standard library and the C functions below. It
//! runs as the machine's administrator, and the program that it starts does not.

#[path = "frame.rs"]
#[allow(clippy::duplicate_mod, dead_code, reason = "see above")]
mod frame;

use frame::{
    CONTROL, END, ERR, FAILED, FILES, GATE, GONE, INPUT, JOB, LONGEST, OUT, STARTED, receive, send,
    unpack,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{CString, OsStr, OsString, c_char, c_int, c_ulong, c_void},
    fs::{self, File},
    io::{self, Read, Write},
    net::{Shutdown, TcpListener, TcpStream},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            ffi::{OsStrExt, OsStringExt},
            fs::{MetadataExt, chroot},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

/// The user that programs run as.
const USER: u32 = 1000;

/// Connections to the gate at the same time.
const CONNECTIONS: usize = 256;

/// Longer than the steps in which a kernel counts time. Whatever happens to a file after this has
/// another time than what happened before.
const TICK: Duration = Duration::from_millis(20);

const READ_ONLY: c_ulong = 1;
const NO_SUID: c_ulong = 2;
const NO_DEVICES: c_ulong = 4;
const REMOUNT: c_ulong = 32;
const BIND: c_ulong = 4096;
const AF_INET: c_int = 2;
const AF_VSOCK: u16 = 40;
const SOCK_STREAM: c_int = 1;
const SOCK_CLOEXEC: c_int = 0o2_000_000;
const PR_SET_NO_NEW_PRIVS: c_int = 38;
const RLIMIT_CORE: c_int = 4;
const RLIMIT_NPROC: c_int = 6;
const SIGKILL: c_int = 9;
const GET_FLAGS: c_ulong = 0x8913;
const SET_FLAGS: c_ulong = 0x8914;

unsafe extern "C" {
    fn mount(
        source: *const c_char,
        target: *const c_char,
        kind: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn socket(family: c_int, kind: c_int, protocol: c_int) -> c_int;
    fn connect(socket: c_int, address: *const VsockAddress, length: u32) -> c_int;
    fn shutdown(socket: c_int, how: c_int) -> c_int;
    fn ioctl(file: c_int, request: c_ulong, ...) -> c_int;
    fn setrlimit(resource: c_int, limit: *const [u64; 2]) -> c_int;
    fn prctl(option: c_int, ...) -> c_int;
    fn setsid() -> c_int;
    fn kill(process: c_int, signal: c_int) -> c_int;
    fn waitpid(process: c_int, status: *mut c_int, options: c_int) -> c_int;
    fn sethostname(name: *const c_char, length: usize) -> c_int;
}

#[repr(C)]
struct VsockAddress {
    family: u16,
    reserved: u16,
    port: u32,
    machine: u32,
    rest: [u8; 4],
}

/// A request about a network interface.
#[repr(C)]
struct Interface {
    name: [u8; 16],
    flags: i16,
    rest: [u8; 22],
}

/// What Rizy asks for.
struct Job {
    program: OsString,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
    folder: PathBuf,
    /// What it may read or also change, in the order of their paths.
    grants: Vec<(PathBuf, bool)>,
    /// What stays as it is inside of those.
    fixed: BTreeSet<PathBuf>,
    /// The certificate that programs have to trust and where they look for it, if there is a gate.
    gate: Option<(Vec<u8>, PathBuf, u16)>,
    processes: u64,
    /// Bytes in `/tmp`.
    scratch: u64,
}

impl Job {
    fn read(packed: &[u8]) -> Option<Self> {
        let lists = unpack(packed)?;
        let [
            program,
            args,
            env,
            places,
            readable,
            writable,
            fixed,
            gate,
            limits,
        ] = lists.try_into().ok()?;
        let text = |bytes: Vec<u8>| OsString::from_vec(bytes);
        let [program] = program.try_into().ok()?;
        let [folder] = places.try_into().ok()?;
        let (pairs, _) = env.as_chunks::<2>();
        let pairs = pairs.iter().cloned();
        let env = pairs.map(|[name, value]| (text(name), text(value)));
        let marked = |list: Vec<Vec<u8>>, writable| {
            let paths = list.into_iter().map(OsString::from_vec);
            paths.map(move |path| (PathBuf::from(path), writable))
        };
        let grants: BTreeMap<_, _> = marked(readable, false)
            .chain(marked(writable, true))
            .collect();
        let number = |bytes: &[u8]| std::str::from_utf8(bytes).ok()?.parse::<u64>().ok();
        let gate = match <[Vec<u8>; 3]>::try_from(gate) {
            Ok([certificate, place, port]) => Some((
                certificate,
                text(place).into(),
                u16::try_from(number(&port)?).ok()?,
            )),
            Err(none) if none.is_empty() => None,
            Err(_) => return None,
        };
        let [processes, scratch] = <[Vec<u8>; 2]>::try_from(limits).ok()?;
        Some(Self {
            program: text(program),
            args: args.into_iter().map(text).collect(),
            env: env.collect(),
            folder: text(folder).into(),
            grants: grants.into_iter().collect(),
            fixed: fixed.into_iter().map(|path| text(path).into()).collect(),
            gate,
            processes: number(&processes)?,
            scratch: number(&scratch)?,
        })
    }
}

#[cfg_attr(test, allow(dead_code, reason = "it needs a machine of its own"))]
fn main() {
    let ready = prepare_devices().and_then(|()| vsock(CONTROL));
    let Ok(mut host) = ready else {
        // Rizy notices that nobody calls. Ending would only crash the kernel.
        return sleep();
    };
    if let Err(reason) = work(&mut host) {
        let _ = send(&mut host, FAILED, reason.as_bytes());
    }
    // Rizy switches the machine off.
    sleep();
}

fn sleep() {
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

fn prepare_devices() -> Result<(), String> {
    for folder in ["/dev", "/system", "/changes", "/root"] {
        let _ = fs::create_dir(folder);
    }
    prefer_an_end();
    attach("devices", "/dev", "devtmpfs", NO_SUID, "")
}

/// Makes the kernel stop a program when memory is short. Otherwise it would rather forget the files of
/// running programs and read them again, over and over, until the time is up.
fn prefer_an_end() {
    let _ = fs::create_dir("/settings");
    // Without this it is only slower. Programs do not see this folder.
    if attach("settings", "/settings", "sysfs", NO_SUID, "").is_ok() {
        for (name, value) in [("enabled", "y"), ("min_ttl_ms", "1000")] {
            let _ = fs::write(Path::new("/settings/kernel/mm/lru_gen").join(name), value);
        }
    }
}

/// Does everything that Rizy asks for.
fn work(host: &mut File) -> Result<(), String> {
    let job = match receive(host) {
        Ok((JOB, packed)) => Job::read(&packed).ok_or("the job cannot be read")?,
        _ => return Err("no job arrived".into()),
    };
    prepare_system(&job)?;
    unpack_files(host)?;
    close(&job)?;
    let before = look(&job);
    thread::sleep(TICK);
    if let Some((_, _, port)) = &job.gate {
        open_gate(*port)?;
    }
    send(host, STARTED, b"").map_err(said("nobody listens"))?;
    let code = run(&job, host);
    report(&job, &before, host).map_err(said("its changes cannot be collected"))?;
    // If this fails, there is nobody left to tell.
    let _ = send(host, END, &code.to_le_bytes());
    Ok(())
}

fn said(what: &str) -> impl Fn(io::Error) -> String {
    move |error| format!("{what}: {error}")
}

/// Puts the system together: the image, which cannot be changed, and on top of it a place in memory.
fn prepare_system(job: &Job) -> Result<(), String> {
    attach("/dev/vda", "/system", "squashfs", READ_ONLY | NO_SUID, "")?;
    let plain = NO_SUID | NO_DEVICES;
    attach("changes", "/changes", "tmpfs", NO_SUID, "mode=755")?;
    for folder in ["/changes/new", "/changes/work"] {
        fs::create_dir(folder).map_err(said(folder))?;
    }
    let layers = "lowerdir=/system,upperdir=/changes/new,workdir=/changes/work";
    attach("system", "/root", "overlay", NO_SUID, layers)?;
    attach("processes", "/root/proc", "proc", plain, "")?;
    attach("/dev", "/root/dev", "", BIND, "")?;
    for (place, kind, options) in [
        ("/root/dev/pts", "devpts", "ptmxmode=666,mode=620"),
        ("/root/dev/shm", "tmpfs", "mode=1777,size=25%"),
    ] {
        let _ = fs::create_dir(place);
        attach(kind, place, kind, plain, options)?;
    }
    let scratch = format!("mode=1777,size={}", job.scratch);
    attach("scratch", "/root/tmp", "tmpfs", NO_SUID, &scratch)?;
    chroot("/root").map_err(said("the new root"))?;
    std::env::set_current_dir("/").map_err(said("the new root"))?;
    // SAFETY: the name is seven bytes long.
    unsafe { sethostname(c"sandbox".as_ptr(), 7) };
    if let Some((certificate, place, _)) = &job.gate {
        if let Some(folder) = place.parent() {
            fs::create_dir_all(folder).map_err(said("certificates"))?;
        }
        let _ = fs::remove_file(place);
        fs::write(place, certificate).map_err(said("certificates"))?;
    }
    Ok(())
}

/// Unpacks the files that the program may use.
fn unpack_files(host: &mut File) -> Result<(), String> {
    let mut tar = Command::new("/usr/bin/tar");
    tar.args(["--extract", "--preserve-permissions", "--numeric-owner"]);
    tar.args(["--delay-directory-restore", "--directory=/", "--file=-"]);
    tar.stdin(Stdio::piped()).stdout(Stdio::null());
    let mut is_empty = true;
    let (mut child, mut complaints) = (None, None);
    loop {
        let (kind, part) = receive(host).map_err(said("files"))?;
        if kind != FILES {
            return Err("files were expected".into());
        }
        if part.is_empty() {
            break;
        }
        if is_empty {
            tar.stderr(Stdio::piped());
            let mut started = tar.spawn().map_err(said("tar"))?;
            // Many complaints must not hold it up.
            let stderr = started.stderr.take();
            complaints = Some(thread::spawn(move || {
                let mut all = Vec::new();
                if let Some(mut stderr) = stderr {
                    let _ = stderr.read_to_end(&mut all);
                }
                all
            }));
            child = Some(started);
            is_empty = false;
        }
        if let Some(stdin) = child.as_mut().and_then(|child| child.stdin.as_mut()) {
            // If it ended early, it says why below.
            let _ = stdin.write_all(&part);
        }
    }
    let Some(mut child) = child else {
        return Ok(());
    };
    drop(child.stdin.take());
    let ended = child.wait().map_err(said("tar"))?;
    let complaints = complaints.and_then(|all| all.join().ok());
    if ended.success() {
        return Ok(());
    }
    let complaints = complaints.unwrap_or_default();
    let reason = String::from_utf8_lossy(&complaints);
    let reason: String = reason.chars().take(500).collect();
    Err(format!("the files cannot be unpacked: {}", reason.trim()))
}

/// Allows changes only where the program may make them.
fn close(job: &Job) -> Result<(), String> {
    let hold = |path: &Path, is_open: bool| {
        attach_path(path, path, BIND)?;
        let mode = if is_open { 0 } else { READ_ONLY };
        attach_path(path, path, BIND | REMOUNT | NO_SUID | mode)
    };
    for (path, is_writable) in &job.grants {
        hold(path, *is_writable)?;
    }
    for path in &job.fixed {
        // Something that was removed from the project in the meantime needs no protection.
        if path.symlink_metadata().is_ok() {
            hold(path, false)?;
        }
    }
    let root = Path::new("/");
    attach_path(root, root, BIND | REMOUNT | NO_SUID | READ_ONLY)
}

fn attach(
    source: &str,
    place: &str,
    kind: &str,
    flags: c_ulong,
    options: &str,
) -> Result<(), String> {
    raw_mount(source.as_ref(), place.as_ref(), kind, flags, options)
}

fn attach_path(source: &Path, place: &Path, flags: c_ulong) -> Result<(), String> {
    raw_mount(source.as_os_str(), place.as_os_str(), "", flags, "")
}

fn raw_mount(
    source: &OsStr,
    place: &OsStr,
    kind: &str,
    flags: c_ulong,
    options: &str,
) -> Result<(), String> {
    let name = |text: &[u8]| CString::new(text).map_err(|error| error.to_string());
    let (from, to) = (name(source.as_bytes())?, name(place.as_bytes())?);
    let (kind, options) = (name(kind.as_bytes())?, name(options.as_bytes())?);
    // SAFETY: all of them are texts that end with a zero byte and live until the call returns.
    let done = unsafe {
        let options = options.as_ptr().cast();
        mount(from.as_ptr(), to.as_ptr(), kind.as_ptr(), flags, options)
    };
    if done == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    Err(format!("{} cannot be mounted: {error}", place.display()))
}

/// Connects to a port of Rizy's.
fn vsock(port: u32) -> Result<File, String> {
    // SAFETY: this makes a new socket or fails.
    let number = unsafe { socket(AF_VSOCK.into(), SOCK_STREAM | SOCK_CLOEXEC, 0) };
    if number < 0 {
        return Err(io::Error::last_os_error().to_string());
    }
    // SAFETY: the socket was just made, and nobody else knows it.
    let socket = unsafe { File::from_raw_fd(number) };
    let address = VsockAddress {
        family: AF_VSOCK,
        reserved: 0,
        port,
        // The one that hosts this one.
        machine: 2,
        rest: [0; 4],
    };
    // SAFETY: the address is 16 bytes long and in the form that the kernel expects.
    match unsafe { connect(number, &raw const address, 16) } {
        0 => Ok(socket),
        _ => Err(io::Error::last_os_error().to_string()),
    }
}

/// Leads programs that connect to `port` of this machine to the gate.
fn open_gate(port: u16) -> Result<(), String> {
    let mut loopback = Interface {
        name: *b"lo\0\0\0\0\0\0\0\0\0\0\0\0\0\0",
        flags: 0,
        rest: [0; 22],
    };
    // SAFETY: this makes a new socket or fails.
    let number = unsafe { socket(AF_INET, SOCK_STREAM | SOCK_CLOEXEC, 0) };
    if number < 0 {
        return Err(said("the network")(io::Error::last_os_error()));
    }
    // SAFETY: the socket was just made, and nobody else knows it.
    let network = unsafe { File::from_raw_fd(number) };
    // SAFETY: the kernel reads and writes the 40 bytes of the request, which outlives the calls.
    let done = unsafe {
        let request = &raw mut loopback;
        ioctl(network.as_raw_fd(), GET_FLAGS, request) == 0 && {
            (*request).flags |= 1;
            ioctl(network.as_raw_fd(), SET_FLAGS, request) == 0
        }
    };
    if !done {
        return Err(said("the network")(io::Error::last_os_error()));
    }
    let listener = TcpListener::bind(("127.0.0.1", port)).map_err(said("the gate"))?;
    let count = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if count.load(Ordering::SeqCst) >= CONNECTIONS {
                continue;
            }
            count.fetch_add(1, Ordering::SeqCst);
            let count = Arc::clone(&count);
            thread::spawn(move || {
                let _ = pass_on(&stream);
                count.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    Ok(())
}

/// Passes everything on between a program and the gate, until one of them has nothing more to say.
/// The machine's socket cannot tell Rizy that only one direction has ended, so both end together.
fn pass_on(program: &TcpStream) -> io::Result<()> {
    let gate = vsock(GATE).map_err(io::Error::other)?;
    let end = || {
        let _ = program.shutdown(Shutdown::Both);
        // SAFETY: this ends the connection and changes nothing in this process.
        unsafe { shutdown(gate.as_raw_fd(), 2) };
    };
    thread::scope(|scope| {
        scope.spawn(|| {
            let _ = io::copy(&mut &*program, &mut &gate);
            end();
        });
        let _ = io::copy(&mut &gate, &mut &*program);
        end();
    });
    Ok(())
}

/// Runs the program and returns its exit code.
fn run(job: &Job, host: &File) -> i32 {
    let mut program = Command::new(&job.program);
    program.args(&job.args).env_clear();
    program.envs(job.env.iter().map(|(name, value)| (name, value)));
    program.current_dir(&job.folder).uid(USER).gid(USER);
    program.stdin(Stdio::piped()).stdout(Stdio::piped());
    program.stderr(Stdio::piped());
    let (no_core, processes) = ([0, 0], [job.processes; 2]);
    let restrict = move || {
        // SAFETY: these change only this process, and read no memory but the two numbers.
        let done = unsafe {
            setrlimit(RLIMIT_CORE, &raw const no_core) == 0
                && setrlimit(RLIMIT_NPROC, &raw const processes) == 0
                && prctl(
                    PR_SET_NO_NEW_PRIVS,
                    1 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                    0 as c_ulong,
                ) == 0
                && setsid() >= 0
        };
        done.then_some(()).ok_or_else(io::Error::last_os_error)
    };
    // SAFETY: between fork and exec, `restrict` makes only system calls.
    unsafe { program.pre_exec(restrict) };
    // If memory runs out, the program is to be stopped and not this one.
    let spare = |score: &str| fs::write("/proc/self/oom_score_adj", score);
    let _ = spare("0");
    let started = program.spawn();
    let _ = spare("-1000");
    let to_host = Mutex::new(host);
    let tell = |kind, part: &[u8]| {
        let mut host = to_host.lock().unwrap_or_else(PoisonError::into_inner);
        send(&mut *host, kind, part)
    };
    let mut child = match started {
        Ok(child) => child,
        Err(error) => {
            let reason = format!("{} cannot be started: {error}\n", job.program.display());
            let _ = tell(ERR, reason.as_bytes());
            return 127;
        }
    };
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    // It is not waited for: its last message may never come if the program ends first.
    if let Ok(mut host) = host.try_clone() {
        thread::spawn(move || {
            let mut stdin = stdin;
            while let Ok((INPUT, part)) = receive(&mut host)
                && !part.is_empty()
            {
                // A program need not read its input.
                if let Some(open) = &mut stdin
                    && open.write_all(&part).is_err()
                {
                    stdin = None;
                }
            }
        });
    }
    thread::scope(|scope| {
        scope.spawn(|| copy_out(stdout, |part| tell(OUT, part)));
        scope.spawn(|| copy_out(stderr, |part| tell(ERR, part)));
        let code = wait_for(child.id());
        // What it left behind would keep its output open, and could still change files.
        // SAFETY: this stops every process but this one.
        unsafe { kill(-1, SIGKILL) };
        code
    })
}

/// Waits for a process, and removes all others that end meanwhile: the first program has to.
fn wait_for(process: u32) -> i32 {
    loop {
        let mut status = 0;
        // SAFETY: the kernel writes only the status.
        let ended = unsafe { waitpid(-1, &raw mut status, 0) };
        if u32::try_from(ended) == Ok(process) {
            return exit_code(status);
        }
        if ended < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return 255;
        }
    }
}

/// 128 plus the number of the signal, if one ended it.
fn exit_code(status: i32) -> i32 {
    match status & 0x7f {
        0 => (status >> 8) & 0xff,
        signal => 128 + signal,
    }
}

fn copy_out(from: Option<impl Read>, mut tell: impl FnMut(&[u8]) -> io::Result<()>) {
    let Some(mut from) = from else { return };
    let mut buffer = vec![0; LONGEST];
    while let Ok(length @ 1..) = from.read(&mut buffer) {
        if tell(&buffer[..length]).is_err() {
            return;
        }
    }
}

/// What a file looked like. If any of it changes, the file may have.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Look {
    mode: u32,
    /// All zero for a folder: that something in it changed shows elsewhere.
    rest: [i64; 6],
}

/// The kind of a file, as part of its mode.
const KIND: u32 = 0o170_000;
const FOLDER: u32 = 0o040_000;
const FILE: u32 = 0o100_000;
const LINK: u32 = 0o120_000;

impl Look {
    fn at(path: &Path) -> Option<Self> {
        let file = path.symlink_metadata().ok()?;
        let rest = if file.is_dir() {
            [0; 6]
        } else {
            [
                file.ino().cast_signed(),
                file.size().cast_signed(),
                file.mtime(),
                file.mtime_nsec(),
                file.ctime(),
                file.ctime_nsec(),
            ]
        };
        let mode = file.mode();
        Some(Self { mode, rest })
    }

    fn kind(self) -> u32 {
        self.mode & KIND
    }
}

type Looks = BTreeMap<PathBuf, Look>;

/// Notes how everything looks that the program may change.
fn look(job: &Job) -> Looks {
    let is_closed =
        |path: &Path| job.fixed.contains(path) || job.grants.contains(&(path.to_path_buf(), false));
    let mut found = Looks::new();
    for (path, is_writable) in &job.grants {
        if *is_writable {
            look_into(path, &is_closed, &mut found);
        }
    }
    found
}

fn look_into(path: &Path, is_closed: &dyn Fn(&Path) -> bool, found: &mut Looks) {
    if is_closed(path) {
        return;
    }
    let Some(look) = Look::at(path) else { return };
    // Sockets and the like mean nothing outside.
    if [FOLDER, FILE, LINK].contains(&look.kind()) {
        found.insert(path.into(), look);
    }
    if look.kind() == FOLDER {
        for entry in fs::read_dir(path).into_iter().flatten().flatten() {
            look_into(&entry.path(), is_closed, found);
        }
    }
}

/// What has to be removed outside, and what has to be copied there afterwards.
fn compare(before: &Looks, after: &Looks) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let is_gone = |(path, old): &(&PathBuf, &Look)| {
        let new = after.get(*path);
        new.is_none_or(|new| new.kind() != old.kind())
    };
    // What is inside a folder comes before the folder.
    let gone = before.iter().rev().filter(is_gone);
    let changed = after
        .iter()
        .filter(|(path, new)| before.get(*path) != Some(*new));
    (
        gone.map(|(path, _)| path.clone()).collect(),
        changed.map(|(path, _)| path.clone()).collect(),
    )
}

/// The paths, each followed by a zero byte.
fn list(paths: &[PathBuf]) -> Vec<u8> {
    let bytes = |path: &PathBuf| [path.as_os_str().as_bytes(), b"\0"].concat();
    paths.iter().flat_map(bytes).collect()
}

/// Sends what the program did to its files.
fn report(job: &Job, before: &Looks, host: &mut impl Write) -> io::Result<()> {
    let (gone, changed) = compare(before, &look(job));
    for part in list(&gone).chunks(LONGEST) {
        send(host, GONE, part)?;
    }
    if !changed.is_empty() {
        let mut tar = Command::new("/usr/bin/tar");
        // It insists on the folder coming before the names.
        tar.args(["--create", "--directory=/", "--numeric-owner"]);
        tar.args(["--no-recursion", "--null"]);
        tar.args(["--verbatim-files-from", "--files-from=-", "--file=-"]);
        tar.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut tar = tar.stderr(Stdio::null()).spawn()?;
        let (names, stdin) = (list(&changed), tar.stdin.take());
        let feeder = thread::spawn(move || stdin.map(|mut stdin| stdin.write_all(&names)));
        let mut sent = Ok(());
        copy_out(tar.stdout.take(), |part| {
            sent = send(host, FILES, part);
            sent.as_ref().map_err(|error| error.kind().into()).copied()
        });
        sent?;
        let _ = feeder.join();
        if !tar.wait()?.success() {
            return Err(io::Error::other("tar failed"));
        }
    }
    send(host, FILES, b"")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn job(folder: &Path, fixed: &[&str]) -> Job {
        Job {
            program: "true".into(),
            args: Vec::new(),
            env: Vec::new(),
            folder: folder.into(),
            grants: vec![(folder.into(), true), (folder.join("input"), false)],
            fixed: fixed.iter().map(|name| folder.join(name)).collect(),
            gate: None,
            processes: 1,
            scratch: 1,
        }
    }

    #[test]
    fn what_a_program_did_to_its_files_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for folder in ["kept", "removed", "input", ".git", "to-file"] {
            fs::create_dir(at(folder)).unwrap();
            fs::write(at(folder).join("a"), "1").unwrap();
        }
        for file in ["same", "secretly", "edited", "deleted", "mode", "to-link"] {
            fs::write(at(file), "1").unwrap();
        }
        let job = job(dir.path(), &[".git"]);
        let before = look(&job);
        thread::sleep(TICK);
        fs::write(at("edited"), "2").unwrap();
        // Of the same length, and with its time set back.
        let time = fs::metadata(at("secretly")).unwrap().modified().unwrap();
        fs::write(at("secretly"), "2").unwrap();
        let file = File::options().write(true).open(at("secretly")).unwrap();
        file.set_modified(time).unwrap();
        fs::write(at("new"), "1").unwrap();
        fs::write(at("kept/new"), "1").unwrap();
        fs::write(at("input/new"), "1").unwrap();
        fs::write(at(".git/new"), "1").unwrap();
        fs::create_dir(at("empty")).unwrap();
        for file in ["deleted", "to-link", "to-file/a"] {
            fs::remove_file(at(file)).unwrap();
        }
        symlink("same", at("to-link")).unwrap();
        fs::remove_dir(at("to-file")).unwrap();
        fs::write(at("to-file"), "1").unwrap();
        fs::set_permissions(at("mode"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(at("removed")).unwrap();
        let (gone, changed) = compare(&before, &look(&job));
        let all = |names: &[&str]| names.iter().map(|name| at(name)).collect::<Vec<_>>();
        let expected = [
            "to-link",
            "to-file/a",
            "to-file",
            "removed/a",
            "removed",
            "deleted",
        ];
        assert_eq!(gone, all(&expected));
        let expected = [
            "edited", "empty", "kept/new", "mode", "new", "secretly", "to-file", "to-link",
        ];
        assert_eq!(changed, all(&expected));
    }

    #[test]
    fn a_program_that_did_nothing_changed_nothing() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("file"), "1").unwrap();
        let job = job(dir.path(), &[]);
        let before = look(&job);
        fs::read(dir.path().join("file")).unwrap();
        assert_eq!(compare(&before, &look(&job)), (vec![], vec![]));
    }

    #[test]
    fn messages_and_lists_arrive_as_they_were_sent() {
        let lists = vec![vec![b"a".to_vec(), vec![]], vec![], vec![vec![0, 255]]];
        let packed = frame::pack(&lists);
        assert_eq!(unpack(&packed), Some(lists));
        assert_eq!(unpack(&packed[..packed.len() - 1]), None);
        assert_eq!(unpack(&[&packed[..], b"x"].concat()), None);
        assert_eq!(unpack(&[255; 8]), None);
        let mut sent = Vec::new();
        send(&mut sent, OUT, b"text").unwrap();
        assert_eq!(receive(&mut &sent[..]).unwrap(), (OUT, b"text".to_vec()));
    }

    #[test]
    fn changes_are_sent_as_an_archive_that_tar_can_read() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::write(at("old"), "1").unwrap();
        let job = job(dir.path(), &[]);
        let before = look(&job);
        fs::remove_file(at("old")).unwrap();
        fs::write(at("--new file"), "2").unwrap();
        fs::create_dir(at("folder")).unwrap();
        fs::write(at("folder/file"), "2").unwrap();
        symlink("folder", at("link")).unwrap();
        let mut sent = Vec::new();
        report(&job, &before, &mut sent).unwrap();
        let (mut from, mut gone, mut archive) = (&sent[..], Vec::new(), Vec::new());
        loop {
            match receive(&mut from).unwrap() {
                (GONE, part) => gone.extend(part),
                (FILES, part) if part.is_empty() => break,
                (FILES, part) => archive.extend(part),
                (kind, _) => panic!("{kind}"),
            }
        }
        assert!(from.is_empty());
        assert_eq!(gone, list(&[at("old")]));
        let mut tar = Command::new("tar");
        tar.arg("--list")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        let mut tar = tar.spawn().unwrap();
        tar.stdin.take().unwrap().write_all(&archive).unwrap();
        let names = String::from_utf8(tar.wait_with_output().unwrap().stdout).unwrap();
        let place = dir.path().strip_prefix("/").unwrap().display();
        let expected =
            format!("{place}/--new file\n{place}/folder/\n{place}/folder/file\n{place}/link\n");
        assert_eq!(names, expected);
    }

    #[test]
    fn a_job_arrives_as_it_was_given() {
        use crate::{MachineFiles, MicroVm, ProcessSandbox, grants};
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().canonicalize().unwrap().join(name);
        for folder in ["in", "out/.git"] {
            fs::create_dir_all(at(folder)).unwrap();
        }
        let mut command = crate::Command::new("work");
        command.args = vec!["".into(), "a b".into()];
        command.env.insert("NAME".into(), "a=b".into());
        command.reads = vec![at("in")];
        command.writes = vec![at("out")];
        let outer = ProcessSandbox::new(dir.path());
        let (scratch, processes) = (outer.limits.scratch, outer.limits.processes);
        let machine = MicroVm::new(outer, MachineFiles::in_folder(dir.path()));
        let shown = grants::show(&command, dir.path()).unwrap();
        let job = Job::read(&machine.job(&command, &shown, None, 7)).unwrap();
        assert_eq!(job.program, "work");
        assert_eq!(job.args, ["", "a b"]);
        assert!(job.env.contains(&("NAME".into(), "a=b".into())));
        assert!(job.env.contains(&("HOME".into(), "/tmp".into())));
        assert_eq!(job.folder, at("out"));
        assert_eq!(job.grants, [(at("in"), false), (at("out"), true)]);
        assert_eq!(job.fixed, BTreeSet::from([at("out/.git")]));
        assert!(job.gate.is_none());
        assert_eq!(job.scratch, scratch + 7);
        assert_eq!(job.processes, u64::from(processes));
    }

    #[test]
    fn an_exit_code_says_which_signal_ended_a_program() {
        assert_eq!([exit_code(3 << 8), exit_code(0), exit_code(9)], [3, 0, 137]);
    }
}
