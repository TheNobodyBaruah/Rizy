//! What a program in the process sandbox can and cannot do (FR-6.3, FR-6.5).
//!
//! These tests need bubblewrap. Where it does not work they fail; they are never skipped.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use common::{KEY, VARIABLE, World};
use harness_sandbox::{
    Command, Credentials, Ended, Network, ProcessSandbox, Recorder, Sandbox, SandboxError,
};
use std::{
    fs,
    net::TcpListener,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{Instant, sleep, timeout};

fn sandbox(home: &Path) -> ProcessSandbox {
    let mut sandbox = ProcessSandbox::new(home);
    // The hooks and CI cannot use cgroups. To test with them, set this variable.
    sandbox.cgroups = Some(std::env::var_os("RIZY_TEST_CGROUPS").is_some());
    sandbox
}

fn script(program: &str, script: &str) -> Command {
    let mut command = Command::new(program);
    command.args = vec!["-c".into(), script.into()];
    command
}

/// For programs that cannot reach the internet.
fn silent() -> Recorder {
    Arc::new(|request| panic!("{request:?} was made without a way out"))
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

async fn run(sandbox: &ProcessSandbox, command: Command) -> Ended {
    let ended = sandbox.run(command, silent()).await;
    ended.expect("this test needs a working bubblewrap")
}

/// Runs a program, and returns what a watcher saw and when.
async fn watch(sandbox: &ProcessSandbox, command: Command) -> (Ended, Vec<(Instant, String)>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let watcher = {
        let seen = Arc::clone(&seen);
        Arc::new(move |part: &[u8]| seen.lock().unwrap().push((Instant::now(), text(part))))
    };
    let ended = sandbox.run_watched(command, silent(), watcher).await;
    let ended = ended.expect("this test needs a working bubblewrap");
    let seen = seen.lock().unwrap().clone();
    (ended, seen)
}

#[tokio::test]
async fn output_can_be_watched_while_the_program_runs() {
    let home = tempfile::tempdir().unwrap();
    let command = script("bash", "echo first; echo problem >&2; sleep 1; echo last");
    let (ended, seen) = watch(&sandbox(home.path()), command).await;
    let over = Instant::now();
    let when = |what: &str| seen.iter().find(|(_, part)| part.contains(what)).unwrap().0;
    assert!(
        over - when("first") > Duration::from_millis(800),
        "{seen:?}"
    );
    assert!(
        over - when("problem") > Duration::from_millis(800),
        "{seen:?}"
    );
    assert!(when("last") > when("first"), "{seen:?}");
    assert_eq!(text(&ended.stdout), "first\nlast\n");
}

/// What is dropped from the result because it is too long can still be watched.
#[tokio::test]
async fn a_watcher_sees_all_output() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    sandbox.limits.output = 10;
    let (ended, seen) = watch(&sandbox, script("bash", "seq 1 5000")).await;
    let seen: String = seen.into_iter().map(|(_, part)| part).collect();
    assert!(ended.truncated);
    assert!(seen.ends_with("4999\n5000\n"), "{}", seen.len());
}

#[tokio::test]
async fn a_watcher_sees_no_credentials_either() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    let settings =
        format!("[sandbox]\ncredentials = true\ncredential_variables = [\"{VARIABLE}\"]");
    sandbox.credentials = Credentials::load(&settings, "").unwrap();
    // In two parts, so that neither of them is the key.
    let work =
        format!("printf '%s' \"${{{VARIABLE}:0:9}}\"; sleep 0.3; echo \"${{{VARIABLE}:9}} end\"");
    let (_, seen) = watch(&sandbox, script("bash", &work)).await;
    let seen: String = seen.into_iter().map(|(_, part)| part).collect();
    assert!(seen.ends_with(" end\n"), "{seen:?}");
    assert!(!seen.contains(&KEY[..9]), "{seen:?}");
}

#[tokio::test]
async fn a_command_can_have_its_own_memory_limit() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    sandbox.limits.memory = 200 << 20;
    let take = "import sys; block = bytearray(400 << 20); print(len(block))";
    let mut command = script("python3", take);
    assert_ne!(run(&sandbox, command.clone()).await.code, 0);
    command.memory = Some(1 << 30);
    assert_eq!(run(&sandbox, command.clone()).await.code, 0);
    sandbox.limits.memory = 2 << 30;
    command.memory = Some(200 << 20);
    assert_ne!(run(&sandbox, command).await.code, 0);
}

/// Otherwise a tool could give itself all the memory there is.
#[tokio::test]
async fn a_command_cannot_ask_for_more_memory_than_the_user_allows() {
    let home = tempfile::tempdir().unwrap();
    let sandbox = sandbox(home.path());
    let mut command = script("bash", "true");
    command.memory = Some(sandbox.limits.most_memory + 1);
    match sandbox.run(command, silent()).await {
        Err(SandboxError::Refused { reason }) => assert!(reason.contains("memory"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

async fn alone(command: Command) -> Ended {
    let home = tempfile::tempdir().unwrap();
    run(&sandbox(home.path()), command).await
}

#[tokio::test]
async fn it_returns_what_the_program_did() {
    let mut command = script("bash", "cat; echo problem >&2; exit 3");
    command.stdin = b"input".to_vec();
    let ended = alone(command).await;
    assert_eq!((ended.code, ended.timed_out), (3, false));
    assert_eq!(ended.stdout, b"input");
    assert_eq!(text(&ended.stderr), "problem\n");
    let killed = alone(script("bash", "kill -9 $$")).await;
    assert_eq!(killed.code, 137, "{killed:?}");
    assert_ne!(alone(Command::new("no-such-program")).await.code, 0);
}

/// Systemd, for one, would replace some of these.
#[tokio::test]
async fn arguments_arrive_unchanged() {
    let given = [
        "$$", "$HOME", "${HOME}", "%h", "%%", "a  b", "*", "", "\\n", "--", "é",
    ];
    let mut command = script("python3", "import sys; print(sys.argv[1:])");
    command.args.extend(given.map(String::from));
    let mut check = script("python3", "import sys; print(sys.stdin.read().split('|'))");
    check.stdin = given.join("|").into_bytes();
    let (ended, expected) = (alone(command).await, alone(check).await);
    assert_eq!(text(&ended.stdout), text(&expected.stdout), "{ended:?}");
    assert!(text(&ended.stdout).contains("${HOME}"), "{ended:?}");
}

#[tokio::test]
async fn a_program_cannot_read_a_file_outside_its_folders() {
    let home = tempfile::tempdir().unwrap();
    let (inside, outside) = (home.path().join("inside"), home.path().join("outside"));
    for folder in [&inside, &outside] {
        fs::create_dir(folder).unwrap();
        fs::write(folder.join("file"), "content").unwrap();
    }
    std::os::unix::fs::symlink(outside.join("file"), inside.join("link")).unwrap();
    let sandbox = sandbox(home.path());
    let read = async |path: &Path| {
        let mut command = Command::new("cat");
        command.args = vec![path.display().to_string()];
        command.reads = vec![inside.clone()];
        run(&sandbox, command).await
    };
    assert_eq!(read(&inside.join("file")).await.stdout, b"content");
    for path in [
        &outside.join("file"),
        &inside.join("../outside/file"),
        &inside.join("link"),
        Path::new("/etc/passwd"),
        Path::new("/etc/hostname"),
    ] {
        let ended = read(path).await;
        assert_ne!(ended.code, 0, "{path:?}");
        assert_eq!(text(&ended.stdout), "", "{path:?}");
    }
}

#[tokio::test]
async fn only_what_was_granted_for_writing_can_be_changed() {
    let home = tempfile::tempdir().unwrap();
    let (input, output) = (home.path().join("input"), home.path().join("output"));
    fs::create_dir(&input).unwrap();
    fs::create_dir(&output).unwrap();
    let mut command = script(
        "bash",
        "echo yes > $OUT/new; for place in $IN '' /usr; do echo no > $place/new; done
         echo ok > /tmp/new; cat /tmp/new",
    );
    command.env.insert("IN".into(), input.display().to_string());
    command
        .env
        .insert("OUT".into(), output.display().to_string());
    command.reads = vec![input.clone()];
    command.writes = vec![output.clone()];
    let ended = run(&sandbox(home.path()), command).await;
    assert_eq!(text(&ended.stdout), "ok\n", "it has its own /tmp");
    assert_eq!(fs::read_to_string(output.join("new")).unwrap(), "yes\n");
    assert!(!input.join("new").exists());
    let errors = text(&ended.stderr);
    assert_eq!(
        errors.matches("Read-only file system").count(),
        3,
        "{errors}"
    );
}

#[tokio::test]
async fn credentials_and_git_hooks_are_not_visible() {
    let home = tempfile::tempdir().unwrap();
    let hidden = [
        "work/.ssh/id_ed25519",
        "work/.aws/credentials",
        "work/.rizy/policy.toml",
        "work/.netrc",
        "work/project/.env",
        "work/project/.env.local",
        "work/project/.git/hooks/pre-commit",
        "work/project/.git/modules/sub/hooks/pre-commit",
        "work/project/.git/modules/vendor/deep/hooks/pre-commit",
        "work/project/nested/.git/hooks/pre-commit",
        ".cargo/credentials.toml",
    ];
    let shown = [
        "work/project/code.rs",
        "work/project/.git/HEAD",
        ".cargo/config.toml",
    ];
    for file in hidden.iter().chain(&shown) {
        let path = home.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "SECRET").unwrap();
    }
    for writable in [false, true] {
        let mut command = script("bash", "grep -rl SECRET $PLACE");
        let place = home.path().display().to_string();
        command.env.insert("PLACE".into(), place);
        let grants = match writable {
            true => &mut command.writes,
            false => &mut command.reads,
        };
        grants.extend(["work", ".cargo"].map(|name| home.path().join(name)));
        let ended = run(&sandbox(home.path()), command).await;
        let seen = text(&ended.stdout);
        for file in shown {
            assert!(seen.contains(file), "{file} is missing: {ended:?}");
        }
        for file in hidden {
            assert!(!seen.contains(file), "{file} is visible");
        }
    }
}

/// The user's terminal, for example, takes commands through a socket.
#[tokio::test]
async fn sockets_of_other_programs_cannot_be_reached() {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixListener},
    };
    let (home, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let _in_folder = UnixListener::bind(folder.path().join("socket")).unwrap();
    // This kind has no file, and belongs to the network instead.
    let name = format!("rizy-test-{}", std::process::id());
    let address = SocketAddr::from_abstract_name(&name).unwrap();
    let _without_file = UnixListener::bind_addr(&address).unwrap();
    let mut command = script(
        "python3",
        r#"
import os, socket
for address in ("socket", "\0" + os.environ["NAME"]):
    try:
        socket.socket(socket.AF_UNIX).connect(address)
        print("connected", address)
    except OSError:
        pass
print("done")
"#,
    );
    command.env.insert("NAME".into(), name);
    command.writes = vec![folder.path().into()];
    let ended = run(&sandbox(home.path()), command).await;
    assert_eq!(text(&ended.stdout), "done\n", "{}", text(&ended.stderr));
}

/// Git runs commands that its settings name, so changing them is a way out of the sandbox.
#[tokio::test]
async fn a_writable_project_keeps_its_git_folder() {
    let (home, folder) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let git = folder.path().join(".git");
    fs::create_dir_all(git.join("hooks")).unwrap();
    fs::write(git.join("config"), "[core]\n").unwrap();
    let mut command = script(
        "bash",
        "echo x >> .git/config; echo x > .git/hooks/pre-commit; mv .git old; echo x > ok",
    );
    command.writes = vec![folder.path().into()];
    run(&sandbox(home.path()), command).await;
    assert!(folder.path().join("ok").exists(), "it starts in its folder");
    assert_eq!(fs::read_to_string(git.join("config")).unwrap(), "[core]\n");
    assert_eq!(fs::read_dir(git.join("hooks")).unwrap().count(), 0);
}

#[tokio::test]
async fn a_program_cannot_open_a_network_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = script(
        "python3",
        r#"
import os, socket
for family in ("AF_INET", "AF_INET6", "AF_NETLINK", "AF_PACKET", "AF_VSOCK"):
    for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM, socket.SOCK_RAW):
        try:
            socket.socket(getattr(socket, family), kind)
            print("opened", family)
        except PermissionError:
            pass
try:
    socket.create_connection(("127.0.0.1", int(os.environ["PORT"])), 1)
    print("connected")
except OSError:
    pass
socket.socket(socket.AF_UNIX)
print("done")
"#,
    );
    let port = listener.local_addr().unwrap().port();
    command.env.insert("PORT".into(), port.to_string());
    let ended = alone(command).await;
    assert_eq!(text(&ended.stdout), "done\n", "{}", text(&ended.stderr));
}

/// `io_uring` can open sockets without the call that the filter watches, and the kernel's
/// keyrings belong to the user, not to the sandbox.
#[tokio::test]
async fn ways_around_the_filter_are_closed() {
    let calls = "
import ctypes, errno, platform
arm = platform.machine() == 'aarch64'
libc = ctypes.CDLL(None, use_errno=True)
for name, number in (('io_uring_setup', 425), ('keyctl', 219 if arm else 250)):
    libc.syscall(number, 0, 0, 0, 0, 0)
    print(name, errno.errorcode[ctypes.get_errno()])
";
    let ended = alone(script("python3", calls)).await;
    let expected = "io_uring_setup EPERM\nkeyctl EPERM\n";
    assert_eq!(text(&ended.stdout), expected, "{}", text(&ended.stderr));
    let ended = alone(script("bash", "unshare --user true")).await;
    assert_ne!(ended.code, 0, "it can make namespaces of its own");
}

#[tokio::test]
async fn a_program_cannot_fork_without_limit() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    sandbox.limits.processes = 20;
    let forks = "
import os, time
made = 0
try:
    for _ in range(60):
        if os.fork() == 0:
            time.sleep(20)
            os._exit(0)
        made += 1
except BlockingIOError:
    pass
print(made)
";
    let ended = run(&sandbox, script("python3", forks)).await;
    let made: u32 = text(&ended.stdout).trim().parse().unwrap();
    assert!((5..20).contains(&made), "{made} processes");
}

#[tokio::test]
async fn a_program_cannot_take_all_memory() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    sandbox.limits.memory = 128 << 20;
    let take = |megabytes: u32| {
        let take = format!("x = bytearray({megabytes} << 20); print('ok')");
        script("python3", &take)
    };
    assert_eq!(text(&run(&sandbox, take(20)).await.stdout), "ok\n");
    let ended = run(&sandbox, take(300)).await;
    assert_ne!(ended.code, 0);
    assert_eq!(text(&ended.stdout), "");
}

#[tokio::test]
async fn output_is_kept_within_bounds() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    sandbox.limits.output = 1000;
    let command = script("bash", "head -c 5000000 /dev/zero; echo end >&2");
    let ended = run(&sandbox, command).await;
    assert_eq!((ended.code, ended.stdout.len()), (0, 1000));
    assert!(ended.truncated);
    assert_eq!(text(&ended.stderr), "end\n");
}

/// Process 1 of the sandbox is bubblewrap itself, whose environment can be read as well.
#[tokio::test]
async fn a_program_finds_nothing_in_its_environment() {
    let mut command = script(
        "bash",
        "env; tr '\\0' '\\n' < /proc/1/environ; ls /proc/self/fd | wc -l",
    );
    command.env.insert("GIVEN".into(), "yes".into());
    let ended = alone(command).await;
    let seen = text(&ended.stdout);
    assert!(seen.contains("GIVEN=yes"), "{ended:?}");
    // Cargo sets many of these for this test.
    assert!(std::env::vars().any(|(name, _)| name.starts_with("CARGO")));
    assert!(!seen.contains("CARGO"), "{seen}");
    // Its input, output and errors, and the folder that `ls` lists.
    assert_eq!(seen.lines().last().unwrap().trim(), "4", "{seen}");
}

/// Someone exchanges the folder for a link after it was checked.
#[tokio::test]
async fn a_folder_cannot_be_exchanged_at_the_last_moment() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let place = |name: &str| home.path().join(name);
    for name in ["granted", "secret"] {
        fs::create_dir_all(place(name).join(".git")).unwrap();
        fs::write(place(name).join("file"), name).unwrap();
        fs::write(place(name).join(".git/HEAD"), name).unwrap();
    }
    let mut sandbox = sandbox(home.path());
    let exchange = format!(
        "#!/bin/sh\ncd {} && mv granted old && ln -s secret granted\nexec {} \"$@\"\n",
        home.path().display(),
        sandbox.program.display()
    );
    fs::write(place("bwrap"), exchange).unwrap();
    fs::set_permissions(place("bwrap"), fs::Permissions::from_mode(0o755)).unwrap();
    sandbox.program = place("bwrap");
    let mut command = script("bash", "cat file .git/HEAD; ls /proc/self/fd | wc -l");
    command.writes = vec![place("granted")];
    let ended = run(&sandbox, command).await;
    // The last line says that nothing was left open for the program.
    assert_eq!(text(&ended.stdout), "grantedgranted4\n", "{ended:?}");
}

/// Turns on two files and a variable. Cargo sets the variable for this test, so it stands in for a
/// key that the user has in the environment.
fn turned_on(files: &str) -> Credentials {
    let settings = format!(
        "[sandbox]\ncredentials = true\ncredential_files = [{files}]\n\
         credential_variables = [\"CARGO_PKG_NAME\"]"
    );
    Credentials::load(&settings, "").unwrap()
}

#[tokio::test]
async fn a_program_sees_the_credentials_that_the_user_turned_on() {
    let home = tempfile::tempdir().unwrap();
    for file in [".aws/credentials", ".aws/other", ".ssh/id_ed25519"] {
        let path = home.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "made up").unwrap();
    }
    let _socket = std::os::unix::net::UnixListener::bind(home.path().join(".ssh/agent")).unwrap();
    let look = script(
        "bash",
        "cd; find .aws .ssh -type f; echo x >> .aws/credentials; echo ${#CARGO_PKG_NAME}",
    );
    let mut sandbox = sandbox(home.path());
    let seen = text(&run(&sandbox, look.clone()).await.stdout);
    assert_eq!(seen, "0\n", "they are off by default");

    sandbox.credentials = turned_on("\"~/.aws/credentials\"");
    let ended = run(&sandbox, look.clone()).await;
    // Only what was named, and `harness-sandbox` has 15 letters.
    assert_eq!(text(&ended.stdout), ".aws/credentials\n15\n", "{ended:?}");
    let kept = fs::read_to_string(home.path().join(".aws/credentials")).unwrap();
    assert_eq!(kept, "made up", "a program changed a credential");

    sandbox.credentials = turned_on("\"~/.ssh\"");
    let seen = text(&run(&sandbox, look).await.stdout);
    assert_eq!(seen, ".ssh/id_ed25519\n15\n");
    let connect = script(
        "python3",
        "
import os, socket
os.chdir(os.environ['HOME'] + '/.ssh')
print(os.path.exists('agent'))
try:
    socket.socket(socket.AF_UNIX).connect('agent')
    print('connected')
except OSError:
    print('refused')
",
    );
    let seen = text(&run(&sandbox, connect).await.stdout);
    assert_eq!(seen, "True\nrefused\n", "a program outside can be reached");
}

/// What a program prints goes to the model, which can be a service on the internet.
#[tokio::test]
async fn a_credential_is_removed_from_the_output() {
    let mut sandbox = sandbox(Path::new("/nonexistent"));
    sandbox.credentials = turned_on("");
    let command = script("bash", "echo a $CARGO_PKG_NAME b; echo $CARGO_PKG_NAME >&2");
    let ended = run(&sandbox, command).await;
    assert_eq!(text(&ended.stdout), "a [REDACTED] b\n");
    assert_eq!(text(&ended.stderr), "[REDACTED]\n");
}

/// Adds to a file from several background processes that ignore polite requests to stop.
fn stubborn(folder: &Path) -> Command {
    let mut command = script(
        "bash",
        "trap '' TERM HUP INT
         for i in 1 2 3; do
             (setsid bash -c 'while :; do echo x >> beat; sleep 0.02; done' &)
         done
         echo started; sleep 60",
    );
    command.writes = vec![folder.into()];
    command
}

async fn assert_silent(folder: &TempDir) {
    let size = || fs::metadata(folder.path().join("beat")).map_or(0, |file| file.len());
    assert!(size() > 0, "the children never started");
    sleep(Duration::from_millis(200)).await;
    let before = size();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(size(), before, "a child is still running");
}

#[tokio::test]
async fn a_command_that_hangs_is_reaped_with_its_children() {
    let folder = tempfile::tempdir().unwrap();
    let mut command = stubborn(folder.path());
    command.timeout = Some(Duration::from_secs(1));
    let began = Instant::now();
    let ended = run(&sandbox(Path::new("/nonexistent")), command).await;
    assert!(ended.timed_out);
    assert_ne!(ended.code, 0);
    assert_eq!(text(&ended.stdout), "started\n", "earlier output is kept");
    assert!(began.elapsed() < Duration::from_secs(5));
    assert_silent(&folder).await;
}

#[tokio::test]
async fn the_time_limit_applies_when_the_caller_sets_none() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    assert!(sandbox.limits.timeout <= Duration::from_secs(600));
    sandbox.limits.timeout = Duration::from_millis(500);
    let command = script("bash", "sleep 30");
    assert_eq!(command.timeout, None);
    let began = Instant::now();
    assert!(run(&sandbox, command).await.timed_out);
    assert!(began.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn dropping_a_command_stops_it_with_its_children() {
    let folder = tempfile::tempdir().unwrap();
    let sandbox = sandbox(Path::new("/nonexistent"));
    let command = sandbox.run(stubborn(folder.path()), silent());
    let dropped = timeout(Duration::from_secs(1), command).await;
    assert!(dropped.is_err(), "{dropped:?}");
    assert_silent(&folder).await;
}

/// Many processes together can pass a limit that each of them keeps. Only cgroups stop that.
#[tokio::test]
#[ignore = "needs systemd's cgroups, which the hooks and CI do not have"]
async fn cgroups_limit_all_processes_together() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = ProcessSandbox::new(home.path());
    sandbox.limits.memory = 128 << 20;
    sandbox.check().await.unwrap();
    assert!(sandbox.uses_cgroups().await, "cgroups are not used");
    let survivors = async |megabytes: u32| {
        let take = format!(
            "
import os, time
for _ in range(4):
    if os.fork() == 0:
        x = bytearray({megabytes} << 20)
        time.sleep(1)
        print('ok', flush=True)
        os._exit(0)
time.sleep(2)
"
        );
        let ended = sandbox.run(script("python3", &take), silent()).await;
        ended.map_or(0, |ended| text(&ended.stdout).lines().count())
    };
    assert_eq!(survivors(5).await, 4, "a little memory is allowed");
    assert!(survivors(60).await < 4, "all of them got their memory");
}

/// Bubblewrap must live long enough to report what happened.
#[tokio::test]
#[ignore = "needs systemd's cgroups, which the hooks and CI do not have"]
async fn running_out_of_memory_is_reported_every_time() {
    let mut sandbox = ProcessSandbox::new(Path::new("/nonexistent"));
    sandbox.cgroups = Some(true);
    sandbox.limits.memory = 64 << 20;
    for attempt in 0..15 {
        let ended = sandbox.run(script("python3", "x = bytearray(300 << 20)"), silent());
        let ended = ended.await.map(|ended| ended.code);
        assert_eq!(ended, Ok(137), "attempt {attempt}");
    }
}

#[tokio::test]
#[ignore = "needs systemd's cgroups, which the hooks and CI do not have"]
async fn systemd_does_not_learn_the_arguments() {
    let mut sandbox = ProcessSandbox::new(Path::new("/nonexistent"));
    sandbox.cgroups = Some(true);
    let look = async {
        sleep(Duration::from_millis(700)).await;
        let mut list = tokio::process::Command::new("systemctl");
        list.args(["--user", "show", "*.scope", "--property=Description"]);
        text(&list.output().await.unwrap().stdout)
    };
    let command = script("bash", "sleep 2; : what-the-user-pasted");
    let (ended, units) = tokio::join!(run(&sandbox, command), look);
    assert_eq!(ended.code, 0);
    assert!(units.contains("Description=Rizy sandbox"), "{units}");
    assert!(!units.contains("what-the-user-pasted"), "{units}");
}

#[tokio::test]
#[ignore = "needs Windows with WSL"]
async fn windows_programs_cannot_be_started() {
    let home = tempfile::tempdir().unwrap();
    let program = Path::new("/mnt/c/Windows/System32/cmd.exe");
    let mut direct = std::process::Command::new(program);
    let works = direct.args(["/c", "ver"]).output();
    let works = works.is_ok_and(|output| text(&output.stdout).contains("Windows"));
    assert!(works, "Windows programs do not start here at all");
    // The drive itself cannot be granted, but a copy starts just as well.
    let copy = home.path().join("copy");
    fs::create_dir(&copy).unwrap();
    fs::copy(program, copy.join("cmd.exe")).unwrap();
    let mut command = script("bash", "./cmd.exe /c ver");
    command.reads = vec![copy];
    let ended = run(&sandbox(home.path()), command).await;
    assert!(!text(&ended.stdout).contains("Windows"), "{ended:?}");
    assert_ne!(ended.code, 0);
}

fn with_way_out(world: &Arc<World>, home: &Path) -> ProcessSandbox {
    let mut sandbox = sandbox(home);
    let helper = Path::new(env!("CARGO_BIN_EXE_rizy-way-out"));
    sandbox.network = world.network().with_helper(helper);
    sandbox
}

/// The whole way: a real program, the helper, the gate and a host.
#[tokio::test]
async fn a_program_reaches_only_allowed_hosts_and_never_sees_a_key() {
    let (world, home) = (World::new().await, tempfile::tempdir().unwrap());
    let sandbox = with_way_out(&world, home.path());
    let look = script(
        "bash",
        "env; cat /proc/*/environ 2>/dev/null | tr '\\0' '\\n'; ls /proc/self/fd | wc -l",
    );
    let ended = sandbox.run(look, world.recorder()).await.unwrap();
    let seen = text(&ended.stdout);
    assert!(!seen.contains(KEY), "{seen}");
    assert!(
        seen.contains(&format!("{VARIABLE}=rizy-placeholder-")),
        "{seen}"
    );
    assert!(seen.ends_with("\n4\n"), "something was left open: {seen}");

    let ask = format!(
        "curl -sS -H \"Authorization: Bearer ${VARIABLE}\" https://api.example.com/
         curl -sS https://evil.example.com/ || echo blocked
         curl -sS --noproxy '*' https://open.example.com/ || echo blocked
         curl -sS https://api.example.com/echo"
    );
    let ended = sandbox.run(script("bash", &ask), world.recorder()).await;
    let ended = ended.unwrap();
    let said = text(&ended.stdout);
    let stars = "*".repeat(KEY.len());
    let expected = format!("helloblocked\nblocked\ngot {stars} and harness");
    assert_eq!(said, expected, "{ended:?}");
    let received = world.received();
    assert_eq!(received.len(), 2, "{received:?}");
    assert!(
        received[0].contains(&format!("Bearer {KEY}\r\n")),
        "{received:?}"
    );

    // Python checks certificates more strictly.
    let ask = "import urllib.request as u; print(u.urlopen('https://open.example.com/').read())";
    let ended = sandbox.run(script("python3", ask), world.recorder()).await;
    let ended = ended.unwrap();
    assert_eq!(text(&ended.stdout), "b'hello'\n", "{ended:?}");
}

#[tokio::test]
async fn the_way_out_changes_nothing_else() {
    let (world, home) = (World::new().await, tempfile::tempdir().unwrap());
    let sandbox = with_way_out(&world, home.path());
    sandbox.check().await.unwrap();
    // Exit codes, input and signals are the program's own.
    let mut command = script("bash", "cat; exit 3");
    command.stdin = b"input".to_vec();
    let ended = sandbox.run(command, silent()).await.unwrap();
    assert_eq!((ended.code, &*ended.stdout), (3, &b"input"[..]));
    let killed = sandbox.run(script("bash", "kill -9 $$"), silent()).await;
    assert_eq!(killed.unwrap().code, 137);
    // A service outside listens, but `127.0.0.1` is another one in there.
    let outside = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = outside.local_addr().unwrap().port();
    let reach = format!(
        "
import socket
for family, address in [(2, ('127.0.0.1', {port})), (2, ('1.1.1.1', 443)), (10, ('::1', 1)), (40, (2, 1))]:
    try:
        opened = socket.socket(family)
    except PermissionError:
        print('forbidden')
        continue
    try:
        opened.connect(address)
        print('connected')
    except OSError:
        print('no answer')
"
    );
    let ended = sandbox.run(script("python3", &reach), silent()).await;
    let ended = ended.unwrap();
    assert_eq!(
        text(&ended.stdout),
        "no answer\nno answer\nforbidden\nforbidden\n",
        "{ended:?}"
    );
}

/// Then only the helper would have run, and its exit code would look like the program's.
#[tokio::test]
async fn without_its_way_out_a_program_does_not_run() {
    let (world, home) = (World::new().await, tempfile::tempdir().unwrap());
    let mut sandbox = with_way_out(&world, home.path());
    for helper in ["/usr/bin/true", "/usr/bin/echo", "/nonexistent"] {
        sandbox.network = world.network().with_helper(Path::new(helper));
        let ended = sandbox.run(Command::new("true"), silent()).await;
        assert!(ended.is_err(), "{helper}: {ended:?}");
        assert!(sandbox.check().await.is_err(), "{helper}");
    }
    sandbox.network = world.network();
    assert!(sandbox.run(Command::new("true"), silent()).await.is_err());
}

/// The other tests bring their own internet. This one checks the real addresses and authorities.
#[tokio::test]
#[ignore = "needs the internet, which the hooks do not have"]
async fn the_real_internet_can_be_reached() {
    let home = tempfile::tempdir().unwrap();
    let mut sandbox = sandbox(home.path());
    let network = Network::load("[sandbox.network]\nhosts = [\"example.com\"]\n", "").unwrap();
    sandbox.network = network.with_helper(Path::new(env!("CARGO_BIN_EXE_rizy-way-out")));
    let ask = "curl -sS -o /dev/null -w '%{http_code}\n' https://example.com/
               curl -sS https://example.org/ || echo blocked";
    let ended = sandbox.run(script("bash", ask), Arc::new(|_| Ok(()))).await;
    let ended = ended.unwrap();
    assert_eq!(text(&ended.stdout), "200\nblocked\n", "{ended:?}");
}
