//! What must never run at all. These tests need no working bubblewrap.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

use harness_sandbox::{Command, Credentials, ProcessSandbox, Sandbox, SandboxError};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    time::Duration,
};
use tempfile::TempDir;

/// For programs that cannot reach the internet.
fn silent() -> harness_sandbox::Recorder {
    std::sync::Arc::new(|request| panic!("{request:?} was made without a way out"))
}

/// A sandbox that uses this script instead of bubblewrap.
fn with_script(dir: &TempDir, script: &str) -> ProcessSandbox {
    let program = dir.path().join("bwrap");
    fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut sandbox = ProcessSandbox::new(dir.path());
    sandbox.program = program;
    sandbox.cgroups = Some(false);
    sandbox
}

async fn assert_unavailable(sandbox: &ProcessSandbox, dir: &TempDir) {
    let work = dir.path().join("work");
    fs::create_dir_all(&work).unwrap();
    let mut command = Command::new("touch");
    command.args = vec![work.join("ran").display().to_string()];
    command.writes = vec![work.clone()];
    let ran = sandbox.run(command, silent()).await;
    let unavailable = matches!(ran, Err(SandboxError::Unavailable { .. }));
    assert!(unavailable, "{ran:?}");
    assert!(sandbox.check().await.is_err(), "the check did not notice");
    assert!(!work.join("ran").exists(), "the program ran unprotected");
}

#[tokio::test]
async fn nothing_runs_if_bubblewrap_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let mut sandbox = with_script(&dir, "exit 0");
    sandbox.program = dir.path().join("nothing-here");
    assert_unavailable(&sandbox, &dir).await;
}

#[tokio::test]
async fn nothing_runs_if_bubblewrap_fails() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "echo no user namespaces >&2; exit 1");
    assert_unavailable(&sandbox, &dir).await;
    let error = sandbox.check().await.unwrap_err().to_string();
    assert!(error.contains("no user namespaces"), "{error}");
}

/// An exit code of 0 proves nothing: bubblewrap has to say itself that the program ran.
#[tokio::test]
async fn success_without_a_report_from_bubblewrap_is_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "exit 0");
    assert_unavailable(&sandbox, &dir).await;
}

#[tokio::test]
async fn a_bubblewrap_that_hangs_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "exec sleep 60");
    let mut command = Command::new("true");
    command.timeout = Some(Duration::from_millis(100));
    let ran = tokio::time::timeout(Duration::from_secs(5), sandbox.run(command, silent())).await;
    assert!(ran.expect("it was not stopped").is_err());
}

async fn assert_refused(sandbox: &ProcessSandbox, command: Command) {
    let shown = format!("{command:?}");
    let ran = sandbox.run(command, silent()).await;
    let refused = matches!(ran, Err(SandboxError::Refused { .. }));
    assert!(refused, "{shown}: {ran:?}");
}

#[tokio::test]
async fn some_places_cannot_be_granted() {
    let home = tempfile::tempdir().unwrap();
    for folder in [".ssh", "project/.git/hooks"] {
        fs::create_dir_all(home.path().join(folder)).unwrap();
    }
    symlink(home.path().join(".ssh"), home.path().join("innocent")).unwrap();
    let sandbox = with_script(&home, "exit 0");
    let system = ["/", "/proc", "/proc/self", "/dev", "/sys", "/run", "/tmp"];
    let own = [
        ".ssh",
        "innocent",
        "project/.git",
        "project/.git/hooks",
        "missing",
        "", // the home folder itself
    ];
    let own = own.iter().map(|name| home.path().join(name));
    for place in system.iter().map(PathBuf::from).chain(own) {
        let mut command = Command::new("true");
        command.reads = vec![place.clone()];
        assert_refused(&sandbox, command).await;
        let mut command = Command::new("true");
        command.writes = vec![place];
        assert_refused(&sandbox, command).await;
    }
}

#[tokio::test]
async fn a_program_cannot_start_outside_its_folders() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "exit 0");
    let mut command = Command::new("true");
    command.folder = Some(dir.path().into());
    assert_refused(&sandbox, command).await;
}

#[tokio::test]
async fn a_real_key_is_not_handed_over() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "exit 0");
    let mut command = Command::new("true");
    let key = format!("nvapi-{}", "a1".repeat(20));
    for hide in [
        |command: &mut Command, key: String| command.args = vec![format!("--key={key}")],
        |command: &mut Command, key: String| command.stdin = key.into_bytes(),
    ] {
        let mut command = Command::new("true");
        hide(&mut command, key.clone());
        assert_refused(&sandbox, command).await;
    }
    command.env.insert("API_KEY".into(), key.clone());
    let error = sandbox.run(command.clone(), silent()).await.unwrap_err();
    assert!(!error.to_string().contains(&key), "the error quotes it");
    assert_refused(&sandbox, command).await;
}

/// Out of memory, for example. The program may have done something, so this must not be
/// mistaken for "it did not start".
#[tokio::test]
async fn a_bubblewrap_that_is_killed_leaves_an_unknown_result() {
    let dir = tempfile::tempdir().unwrap();
    let report = "while [ $1 != --json-status-fd ]; do shift; done
        echo '{\"child-pid\": 5}' > /proc/self/fd/$2; kill -9 $$";
    let ran = with_script(&dir, report)
        .run(Command::new("true"), silent())
        .await;
    assert!(matches!(ran, Err(SandboxError::Lost { .. })), "{ran:?}");
}

/// There, `.ENV` can be another name for `.env`.
#[tokio::test]
#[ignore = "needs a Windows drive at /mnt/c"]
async fn a_windows_drive_cannot_be_granted() {
    let home = tempfile::tempdir().unwrap();
    let folder = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
    assert!(folder.path().starts_with("/mnt/c"), "{folder:?}");
    fs::write(folder.path().join(".env"), "made up").unwrap();
    assert!(folder.path().join(".ENV").exists(), "names are exact here");
    let mut command = Command::new("true");
    command.reads = vec![folder.path().into()];
    assert_refused(&with_script(&home, "exit 0"), command).await;
}

/// Otherwise the program would fail later, and nobody would know why.
#[tokio::test]
async fn a_credential_that_is_turned_on_but_missing_is_reported() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".rizy")).unwrap();
    symlink(home.path().join(".rizy"), home.path().join(".link")).unwrap();
    let mut sandbox = with_script(&home, "exit 0");
    for (setting, name) in [
        ("credential_variables = [\"RIZY_NOT_SET\"]", "RIZY_NOT_SET"),
        ("credential_files = [\"~/.missing\"]", "~/.missing"),
        // It leads to Rizy's own settings.
        ("credential_files = [\"~/.link\"]", "~/.link"),
    ] {
        let settings = format!("[sandbox]\ncredentials = true\n{setting}");
        sandbox.credentials = Credentials::load(&settings, "").unwrap();
        let error = sandbox
            .run(Command::new("true"), silent())
            .await
            .unwrap_err();
        assert!(matches!(error, SandboxError::Refused { .. }), "{error}");
        assert!(error.to_string().contains(name), "{error}");
    }
}

/// Whoever calls it directly gets no weaker protection than the command asks for.
#[tokio::test]
async fn the_process_sandbox_refuses_what_belongs_into_another() {
    let dir = tempfile::tempdir().unwrap();
    let sandbox = with_script(&dir, "touch ran");
    let untrusted = |command: &mut Command| command.untrusted = true;
    let on_a_card = |command: &mut Command| command.gpu = true;
    for need in [untrusted as fn(&mut Command), on_a_card] {
        let mut command = Command::new("true");
        need(&mut command);
        assert_refused(&sandbox, command).await;
    }
}
