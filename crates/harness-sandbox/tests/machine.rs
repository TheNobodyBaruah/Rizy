//! What a program in a virtual machine can and cannot do (FR-6.4).
//!
//! Most of these need `/dev/kvm` and the files that `scripts/vm-files.sh` downloads. The hooks do
//! not have them, so those tests are marked as ignored and have to be run by hand after every change:
//! `cargo test -p harness-sandbox --test machine -- --include-ignored`. Without what they need they
//! fail.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::{KEY, VARIABLE, World};
use harness_sandbox::{
    Command, Credentials, Ended, MachineFiles, MicroVm, Network, ProcessSandbox, Recorder, Sandbox,
    SandboxError,
};
use std::{
    fs,
    net::{TcpListener, TcpStream, UdpSocket},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout};

fn files() -> MachineFiles {
    let folder = std::env::var_os("RIZY_VM_FILES").map(PathBuf::from);
    let usual = || Path::new(&std::env::var_os("HOME").unwrap()).join(".cache/rizy-vm");
    MachineFiles::in_folder(&folder.unwrap_or_else(usual))
}

fn machine(home: &Path) -> MicroVm {
    let mut outer = ProcessSandbox::new(home);
    outer.cgroups = Some(std::env::var_os("RIZY_TEST_CGROUPS").is_some());
    // Several run at once, in tests on small computers too.
    outer.limits.memory = 768 << 20;
    MicroVm::new(outer, files())
}

fn command(program: &str) -> Command {
    Command {
        untrusted: true,
        ..Command::new(program)
    }
}

fn script(program: &str, script: &str) -> Command {
    let args = vec!["-c".into(), script.into()];
    Command {
        args,
        ..command(program)
    }
}

/// For programs that cannot reach the internet.
fn silent() -> Recorder {
    Arc::new(|request| panic!("{request:?} was made without a way out"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

async fn run(machine: &MicroVm, command: Command) -> Ended {
    let ended = machine.run(command, silent()).await;
    ended.expect("this test needs /dev/kvm and the files of scripts/vm-files.sh")
}

async fn alone(command: Command) -> Ended {
    let home = tempfile::tempdir().unwrap();
    run(&machine(home.path()), command).await
}

/// A machine whose files have the right checksums but are of no use, and whose bubblewrap is this
/// script, if given.
fn useless(home: &Path, bubblewrap: Option<&str>) -> MicroVm {
    let mut machine = machine(home);
    for file in [
        &mut machine.files.firecracker,
        &mut machine.files.kernel,
        &mut machine.files.system,
    ] {
        file.path = home.join("empty");
        file.sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into();
    }
    fs::write(home.join("empty"), "").unwrap();
    if let Some(script) = bubblewrap {
        let program = home.join("bwrap");
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        machine.outer.program = program;
    }
    machine
}

/// Panics unless the sandbox could not start and says why.
async fn assert_unavailable(machine: &MicroVm, reason: &str) {
    let asked = Command {
        timeout: Some(Duration::from_secs(5)),
        ..command("true")
    };
    for ended in [
        machine.run(asked, silent()).await.map(|_| ()),
        machine.check().await,
    ] {
        match ended {
            Err(SandboxError::Unavailable { reason: said, .. }) => {
                assert!(said.contains(reason), "{said}");
            }
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn nothing_runs_without_the_right_files() {
    let home = tempfile::tempdir().unwrap();
    type Change = fn(&mut MachineFiles) -> &mut harness_sandbox::MachineFile;
    let each: [Change; 3] = [
        |files| &mut files.firecracker,
        |files| &mut files.kernel,
        |files| &mut files.system,
    ];
    for file in each {
        let mut missing = useless(home.path(), None);
        file(&mut missing.files).path = home.path().join("missing");
        assert_unavailable(&missing, "No such file").await;
        let mut wrong = useless(home.path(), None);
        file(&mut wrong.files).sha256 = "0".repeat(64);
        assert_unavailable(&wrong, "not the expected file").await;
    }
}

#[tokio::test]
async fn nothing_runs_if_the_machine_does_not_start() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = useless(home.path(), Some("echo broken >&2; exit 0"));
    assert_unavailable(&machine, "broken").await;
    machine.outer.program = home.path().join("missing");
    assert_unavailable(&machine, "missing").await;
    // Real bubblewrap, but nothing that could run a machine.
    assert_unavailable(&useless(home.path(), None), "").await;
}

#[tokio::test]
async fn a_machine_that_never_calls_is_given_up() {
    let home = tempfile::tempdir().unwrap();
    let machine = useless(home.path(), Some("exec sleep 60"));
    let started = Instant::now();
    let asked = Command {
        timeout: Some(Duration::from_secs(1)),
        ..command("true")
    };
    let ended = machine.run(asked, silent()).await;
    assert!(
        matches!(ended, Err(SandboxError::Unavailable { .. })),
        "{ended:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[tokio::test]
async fn some_commands_are_refused_before_a_machine_starts() {
    let home = tempfile::tempdir().unwrap();
    let world = World::new().await;
    let mut machine = useless(home.path(), None);
    machine.outer.network = world.network();
    let key = ["sk-ant-", "api03-", &"a".repeat(80)].concat();
    let with_host = |host: &str| Command {
        hosts: vec![host.into()],
        ..command("true")
    };
    let folder = |path: &str| Command {
        reads: vec![path.into()],
        ..command("true")
    };
    for (asked, reason) in [
        (Command::new("true"), "it needs the process sandbox"),
        (
            Command {
                gpu: true,
                ..command("true")
            },
            "it needs the gpu sandbox",
        ),
        (
            Command {
                stdin: key.into_bytes(),
                ..command("true")
            },
            "real credential",
        ),
        (with_host("evil.example.com"), "network.hosts"),
        (
            Command {
                memory: Some(u64::MAX),
                ..command("true")
            },
            "MB of memory",
        ),
        (folder("/proc"), "belongs to the system"),
    ] {
        match machine.run(asked, silent()).await {
            Err(SandboxError::Refused { reason: said }) => assert!(said.contains(reason), "{said}"),
            other => panic!("{reason}: {other:?}"),
        }
    }
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn output_of_a_machine_can_be_watched_while_it_runs() {
    let home = tempfile::tempdir().unwrap();
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let watcher = {
        let seen = Arc::clone(&seen);
        Arc::new(move |part: &[u8]| seen.lock().unwrap().push((Instant::now(), text(part))))
    };
    let command = script("bash", "echo first; sleep 1; echo last");
    let ended = machine(home.path())
        .run_watched(command, silent(), watcher)
        .await;
    let over = Instant::now();
    assert_eq!(ended.unwrap().code, 0);
    let seen = seen.lock().unwrap().clone();
    assert!(seen[0].1.contains("first"), "{seen:?}");
    assert!(over - seen[0].0 > Duration::from_millis(800), "{seen:?}");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_command_can_have_a_machine_with_its_own_size() {
    let home = tempfile::tempdir().unwrap();
    let mut look = script("bash", "grep MemTotal /proc/meminfo | tr -dc 0-9");
    look.memory = Some(400 << 20);
    let ended = run(&machine(home.path()), look).await;
    let kilobytes: u64 = text(&ended.stdout).parse().unwrap();
    assert!((250 << 10..400 << 10).contains(&kilobytes), "{kilobytes}");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_machine_returns_what_the_program_did() {
    let mut command = script("bash", "cat; echo problem >&2; exit 3");
    command.stdin = b"input".to_vec();
    let ended = alone(command).await;
    assert_eq!((ended.code, ended.timed_out), (3, false));
    assert_eq!(ended.stdout, b"input");
    assert_eq!(text(&ended.stderr), "problem\n");
    let killed = alone(script("bash", "kill -9 $$")).await;
    assert_eq!(killed.code, 137, "{killed:?}");
    let missing = alone(self::command("no-such-program")).await;
    assert_eq!(missing.code, 127, "{missing:?}");
    let given = ["$$", "${HOME}", "%h", "a  b", "*", "", "\\n", "--", "é"];
    let mut command = script("python3", "import sys; print(ascii(sys.argv[1:]))");
    command.args.extend(given.map(String::from));
    let ended = alone(command).await;
    let expected = r"['$$', '${HOME}', '%h', 'a  b', '*', '', '\\n', '--', '\xe9']";
    assert_eq!(text(&ended.stdout).trim(), expected, "{ended:?}");
}

/// The other tests use smaller machines.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_machine_starts_with_the_default_limits() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = machine(home.path());
    machine.outer.limits = harness_sandbox::Limits::default();
    machine.check().await.unwrap();
    let ended = run(&machine, script("bash", "grep MemTotal /proc/meminfo")).await;
    let said = text(&ended.stdout);
    let size: u64 = said.split_whitespace().nth(1).unwrap().parse().unwrap();
    assert!((1_800_000..=2 << 20).contains(&size), "{said}");
}

/// From the PRD.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn an_untrusted_script_cannot_see_the_host_filesystem_or_network() {
    let home = tempfile::tempdir().unwrap();
    let marker = home.path().join("marker");
    fs::write(&marker, "of the host").unwrap();
    // The address under which others reach this computer. Nothing is sent.
    let route = UdpSocket::bind("0.0.0.0:0").unwrap();
    let address = match route.connect("192.0.2.1:9") {
        Ok(()) => route.local_addr().unwrap().ip().to_string(),
        Err(_) => "127.0.0.1".into(),
    };
    let listener = TcpListener::bind("0.0.0.0:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    TcpStream::connect((&*address, port)).expect("from outside it must be reachable");
    listener.accept().unwrap();
    listener.set_nonblocking(true).unwrap();
    let look = format!(
        "
import os, socket
print(os.path.exists({marker:?}), os.path.exists('/mnt/c'), os.listdir('/home'))
print(sorted(line.split(':')[0].strip() for line in list(open('/proc/net/dev'))[2:]))
print(os.uname().nodename, os.getuid(), sorted(os.listdir('/tmp')))
targets = [(2, ({address:?}, {port})), (2, ('127.0.0.1', {port})), (2, ('1.1.1.1', 443))]
targets += [(40, (2, port)) for port in (1, 22, 445, 5000, 5001, {port})]
for family, target in targets:
    one = socket.socket(family)
    one.settimeout(2)
    try:
        one.connect(target)
        print('reached', target)
    except OSError:
        pass
"
    );
    let ended = run(&machine(home.path()), script("python3", &look)).await;
    let expected = "False False []\n['lo']\nsandbox 1000 []\n";
    assert_eq!(text(&ended.stdout), expected, "{ended:?}");
    assert!(listener.accept().is_err(), "it reached the host");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_program_is_not_the_administrator_of_its_machine() {
    let look = "
        head -c 1 /dev/vda && echo read
        mount -t tmpfs x /mnt && echo mounted
        unshare --user --map-root-user --mount mount -t tmpfs x /mnt && find /mnt -maxdepth 0 -user 0
        su -c true root </dev/null && echo su
        echo x > /usr/x && echo written
        echo x > /etc/x && echo written
        grep -E 'NoNewPrivs|CapEff|CapBnd' /proc/self/status
        kill -9 1 && echo killed
        cat /proc/1/environ && echo seen
        echo ok";
    let ended = alone(script("bash", look)).await;
    let said = text(&ended.stdout);
    for wrong in ["read", "mounted", "su\n", "written", "killed", "seen"] {
        assert!(!said.contains(wrong), "{wrong}: {ended:?}");
    }
    assert!(said.contains("NoNewPrivs:\t1"), "{ended:?}");
    assert!(said.contains("CapEff:\t0000000000000000"), "{ended:?}");
    assert!(said.ends_with("ok\n"), "{ended:?}");
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn files_are_copied_in_and_changes_come_back() {
    let home = tempfile::tempdir().unwrap();
    let (input, project) = (home.path().join("input"), home.path().join("project"));
    for folder in [
        input.clone(),
        project.join(".git/hooks"),
        project.join("old"),
    ] {
        fs::create_dir_all(folder).unwrap();
    }
    for (path, content) in [
        (input.join("data"), "in"),
        (project.join("edit me"), "1"),
        (project.join("same"), "1"),
        (project.join("old/file"), "1"),
        (project.join(".env"), "private"),
        (project.join(".git/config"), "git"),
        (project.join(".git/hooks/pre-commit"), "hook"),
        (home.path().join("outside"), "outside"),
    ] {
        fs::write(path, content).unwrap();
    }
    let before = fs::metadata(project.join("same")).unwrap();
    let work = "
        pwd
        cat $IN/data 'edit me' .git/config .env; ls .git/hooks | wc -l
        echo 2 > 'edit me'
        mkdir -p new/deep && echo 1 > new/deep/file && chmod 700 new/deep/file
        ln -s deep/file new/link
        rm -r old
        for place in $IN/x .git/x .git/hooks/x .env; do echo no > $place; done
        rm -rf .git .env
        exit 5";
    let mut command = script("bash", work);
    command.env.insert("IN".into(), input.display().to_string());
    command.reads = vec![input.clone()];
    command.writes = vec![project.clone()];
    let ended = run(&machine(home.path()), command).await;
    let place = fs::canonicalize(&project).unwrap();
    let expected = format!("{}\nin1git0\n", place.display());
    assert_eq!(text(&ended.stdout), expected, "{ended:?}");
    assert_eq!(ended.code, 5, "changes count whatever the exit code is");

    let errors = text(&ended.stderr);
    let count = errors.matches("Read-only file system").count();
    assert!(count >= 4, "{errors}");

    let read = |name: &str| fs::read_to_string(project.join(name)).unwrap();
    assert_eq!(read("edit me"), "2\n");
    assert_eq!(read("new/link"), "1\n");
    let mode = fs::metadata(project.join("new/deep/file")).unwrap();
    assert_eq!(mode.permissions().mode() & 0o777, 0o700);
    assert!(!project.join("old").exists());
    let after = fs::metadata(project.join("same")).unwrap();
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    assert_eq!(read(".env"), "private");
    assert_eq!(read(".git/config"), "git");
    assert_eq!(read(".git/hooks/pre-commit"), "hook");
    assert_eq!(fs::read_dir(project.join(".git")).unwrap().count(), 2);
    assert_eq!(fs::read_dir(&input).unwrap().count(), 1);

    // One file only, which can be written in place.
    let mut command = script("bash", "echo 3 > \"$FILE\"; ls \"$(dirname \"$FILE\")\"");
    let file = project.join("same");
    command
        .env
        .insert("FILE".into(), file.display().to_string());
    command.writes = vec![file];
    let ended = run(&machine(home.path()), command).await;
    assert_eq!(text(&ended.stdout), "same\n", "{ended:?}");
    assert_eq!(read("same"), "3\n");
}

/// A link is copied as a link, so what it leads to outside stays unseen and unchanged.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn links_do_not_lead_out_of_a_machine() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    let outside = home.path().join("outside");
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, project.join("link")).unwrap();
    let mut command = script("bash", "cat link; rm link; echo mine > link; cat link");
    command.writes = vec![project.clone()];
    let ended = run(&machine(home.path()), command).await;
    assert_eq!(text(&ended.stdout), "mine\n", "{ended:?}");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    let link = fs::symlink_metadata(project.join("link")).unwrap();
    assert!(link.is_file());
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_program_that_hangs_is_stopped_with_its_machine() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    let mut command = script("bash", "echo began; echo x > file; sleep 100 & sleep 100");
    command.writes = vec![project.clone()];
    command.timeout = Some(Duration::from_secs(4));
    let started = Instant::now();
    let ended = run(&machine(home.path()), command).await;
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!((ended.code, ended.timed_out), (137, true), "{ended:?}");
    assert_eq!(text(&ended.stdout), "began\n");
    let left = fs::read_dir(&project).unwrap().count();
    assert_eq!(left, 0, "work that was cut off must not come back");
}

/// The processes in whose sandbox something from this folder appears, with their number.
fn processes_that_see(folder: &Path) -> Vec<(PathBuf, String)> {
    // Its path is listed as seen from its drive, which can be `/tmp`.
    let folder = folder.file_name().unwrap().to_str().unwrap();
    let all = fs::read_dir("/proc").unwrap().flatten();
    let all = all.map(|entry| entry.path());
    let all = all.filter(|path| {
        let name = fs::read_to_string(path.join("comm"));
        name.is_ok_and(|name| name.trim() == "firecracker")
    });
    let all = all.filter_map(|path| {
        let mounts = fs::read_to_string(path.join("mountinfo")).ok()?;
        mounts.contains(folder).then_some((path, mounts))
    });
    all.collect()
}

/// If a program breaks out of its machine, it is Firecracker, and that must have nothing either.
/// When its command is dropped, all of it ends.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn firecracker_sees_only_its_own_files_and_ends_with_its_command() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = machine(home.path());
    // A kernel in a place of its own, to tell this machine from those of other tests.
    let kernel = home.path().canonicalize().unwrap().join("kernel");
    fs::copy(&machine.files.kernel.path, &kernel).unwrap();
    machine.files.kernel.path = kernel;
    let work = script("bash", "sleep 100");
    let mut running = Box::pin(machine.run(work, silent()));
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut found = Vec::new();
    while found.is_empty() && Instant::now() < deadline {
        let ended = timeout(Duration::from_millis(100), &mut running).await;
        assert!(ended.is_err(), "{ended:?}");
        found = processes_that_see(home.path());
    }
    let [(process, mounts)] = &found[..] else {
        panic!("{found:?}");
    };
    let places = mounts.lines().map(|line| line.split(' ').nth(4).unwrap());
    let places = places.filter(|place| !["/proc", "/dev"].iter().any(|own| place.starts_with(own)));
    let mut places: Vec<_> = places.collect();
    places.sort_unstable();
    let own = [
        "/",
        "/config",
        "/firecracker",
        "/first",
        "/kernel",
        "/sockets",
        "/system",
    ];
    assert_eq!(places, own);
    let status = fs::read_to_string(process.join("status")).unwrap();
    // Its own filter for system calls and ours.
    for line in [
        "CapEff:\t0000000000000000",
        "NoNewPrivs:\t1",
        "Seccomp_filters:\t2",
    ] {
        assert!(status.contains(line), "{line} is missing: {status}");
    }

    drop(running);
    while !processes_that_see(home.path()).is_empty() {
        assert!(Instant::now() < deadline, "the machine is still running");
        sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn what_a_program_leaves_behind_ends_with_it() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    let work = "(trap '' TERM HUP; while :; do echo x >> file; done) & sleep 0.3; echo done";
    let mut command = script("bash", work);
    command.writes = vec![project.clone()];
    let machine = machine(home.path());
    let ended = timeout(Duration::from_secs(30), run(&machine, command));
    let ended = ended.await.expect("it waited for what was left behind");
    assert_eq!(text(&ended.stdout), "done\n");
    let size = || fs::metadata(project.join("file")).unwrap().len();
    let before = size();
    assert!(before > 0);
    sleep(Duration::from_millis(300)).await;
    assert_eq!(size(), before);
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_program_stays_within_the_limits_of_its_machine() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = machine(home.path());
    machine.outer.limits.processes = 30;
    machine.outer.limits.output = 1000;
    machine.outer.limits.scratch = 10 << 20;
    let fork = "for i in $(seq 100); do sleep 5 & done 2>/dev/null; jobs -p | wc -l";
    let ended = run(&machine, script("bash", fork)).await;
    let count: usize = text(&ended.stdout).trim().parse().unwrap_or(0);
    assert!(count < 30, "{ended:?}");
    let fill = "head -c 50M /dev/zero > /tmp/x; stat -c %s /tmp/x";
    let ended = run(&machine, script("bash", fill)).await;
    let size: u64 = text(&ended.stdout).trim().parse().unwrap();
    assert!(size <= 10 << 20, "{ended:?}");
    let ended = run(&machine, script("bash", "yes | head -c 5M; echo end >&2")).await;
    assert_eq!((ended.stdout.len(), ended.truncated), (1000, true));
    assert_eq!(text(&ended.stderr), "end\n", "it was not held up");
    // More than the machine has. Only the program is stopped, or else its result is unknown.
    let eat = "x = [b'x' * (1 << 20) for _ in range(2000)]; print('ate all')";
    let mut eat = script("python3", eat);
    eat.timeout = Some(Duration::from_secs(40));
    match machine.run(eat, silent()).await {
        Ok(ended) => {
            assert!(!ended.timed_out, "it crawled instead of ending: {ended:?}");
            assert_ne!(ended.code, 0, "{ended:?}");
            assert_eq!(text(&ended.stdout), "", "{ended:?}");
        }
        Err(error) => assert!(matches!(error, SandboxError::Lost { .. }), "{error}"),
    }
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn much_input_and_many_files_arrive_complete() {
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    let big: Vec<u8> = (0..20_000_000_u32).map(|n| (n % 251) as u8).collect();
    fs::write(project.join("big"), &big).unwrap();
    let mut command = script("bash", "cat big - > copy; stat -c %s copy");
    command.stdin = vec![b'x'; 5_000_000];
    command.writes = vec![project.clone()];
    let ended = run(&machine(home.path()), command).await;
    assert_eq!(text(&ended.stdout), "25000000\n", "{ended:?}");
    let copy = fs::read(project.join("copy")).unwrap();
    assert!(copy == [&big[..], &vec![b'x'; 5_000_000]].concat());
    // Input that nobody reads.
    let mut command = self::command("true");
    command.stdin = vec![b'x'; 5_000_000];
    assert_eq!(run(&machine(home.path()), command).await.code, 0);
}

#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn machines_know_nothing_of_each_other() {
    let home = tempfile::tempdir().unwrap();
    let machine = machine(home.path());
    // Three, though only two have room at the same time.
    let work = "ls /tmp | wc -l; echo x > /tmp/file; sleep 1; ls /tmp | wc -l";
    let one = || run(&machine, script("bash", work));
    let (a, b, c) = tokio::join!(one(), one(), one());
    for ended in [a, b, c] {
        assert_eq!(text(&ended.stdout), "0\n1\n", "{ended:?}");
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    let ended = run(&machine, script("date", "")).await;
    assert_ne!(ended.code, 0);
    let mut date = command("date");
    date.args = vec!["+%s".into()];
    let there: u64 = text(&run(&machine, date).await.stdout)
        .trim()
        .parse()
        .unwrap();
    assert!(
        there.abs_diff(now.as_secs()) < 60,
        "certificates need the time"
    );
}

/// The switch for real credentials is for trusted programs only.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn real_credentials_never_enter_a_machine() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = machine(home.path());
    let settings =
        format!("[sandbox]\ncredentials = true\ncredential_variables = [\"{VARIABLE}\"]");
    machine.outer.credentials = Credentials::load(&settings, "").unwrap();
    assert_eq!(machine.credentials(), Vec::<String>::new());
    let look = "env; cat /proc/*/environ 2>/dev/null | tr '\\0' '\\n'; echo end";
    let ended = run(&machine, script("bash", look)).await;
    let seen = text(&ended.stdout);
    assert!(!seen.contains(KEY) && !seen.contains(VARIABLE), "{seen}");
    assert!(
        seen.contains("HOME=/tmp\n") && seen.ends_with("end\n"),
        "{seen}"
    );
}

/// The whole way: a real program, the machine's socket, the gate and a host.
#[tokio::test]
#[ignore = "needs /dev/kvm, which the hooks do not have"]
async fn a_machine_reaches_only_the_hosts_it_asked_for_and_never_sees_a_key() {
    let (world, home) = (World::new().await, tempfile::tempdir().unwrap());
    let mut machine = machine(home.path());
    machine.outer.network = world.network();
    let with = |hosts: &[&str], ask: &str| Command {
        hosts: hosts.iter().map(ToString::to_string).collect(),
        ..script("bash", ask)
    };
    let ask = format!(
        "env | grep {VARIABLE}
         curl -sS -H \"Authorization: Bearer ${VARIABLE}\" https://api.example.com/
         curl -sS https://open.example.com/ || echo blocked
         curl -sS https://api.example.com/echo
         python3 -c \"import urllib.request as u; print(u.urlopen('https://api.example.com/').read())\""
    );
    let ended = machine.run(with(&["api.example.com"], &ask), world.recorder());
    let ended = ended.await.unwrap();
    let said = text(&ended.stdout);
    assert!(!said.contains(KEY), "{said}");
    let (first, rest) = said.split_once('\n').unwrap();
    assert!(
        first.starts_with(&format!("{VARIABLE}=rizy-placeholder-")),
        "{said}"
    );
    let stars = "*".repeat(KEY.len());
    let expected = format!("helloblocked\ngot {stars} and harnessb'hello'\n");
    assert_eq!(rest, expected, "{ended:?}");
    let received = world.received();
    assert_eq!(received.len(), 3, "{received:?}");
    assert!(
        received[0].contains(&format!("Bearer {KEY}\r\n")),
        "{received:?}"
    );
    let refused: Vec<_> = world
        .noted()
        .into_iter()
        .filter(|one| one.refused.is_some())
        .collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].host, "open.example.com");

    // It belongs to another host, so not even its placeholder is there.
    let ask = format!("env | grep -c {VARIABLE}; curl -sS https://open.example.com/");
    let ended = machine.run(with(&["open.example.com"], &ask), world.recorder());
    assert_eq!(text(&ended.await.unwrap().stdout), "0\nhello");
    // The user allows two hosts, but this program did not ask.
    let ask = "env | grep -ci proxy; curl -sS -m 5 https://open.example.com/ || echo blocked";
    let ended = machine.run(with(&[], ask), silent()).await.unwrap();
    assert_eq!(text(&ended.stdout), "0\nblocked\n", "{ended:?}");
}

#[tokio::test]
#[ignore = "needs /dev/kvm and the internet, which the hooks do not have"]
async fn a_machine_can_reach_the_real_internet() {
    let home = tempfile::tempdir().unwrap();
    let mut machine = machine(home.path());
    let settings = "[sandbox.network]\nhosts = [\"example.com\"]\n";
    machine.outer.network = Network::load(settings, "").unwrap();
    let ask = "curl -sS -o /dev/null -w '%{http_code}\n' https://example.com/
               curl -sS https://example.org/ || echo blocked";
    let mut command = script("bash", ask);
    command.hosts = vec!["example.com".into()];
    let ended = machine.run(command, Arc::new(|_| Ok(()))).await.unwrap();
    assert_eq!(text(&ended.stdout), "200\nblocked\n", "{ended:?}");
}
