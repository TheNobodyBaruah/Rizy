//! Tools cannot reach files outside their folder (FR-6.2).
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

use harness_sandbox::{Fence, FenceError};
use std::{
    fs,
    io::Read,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
};
use tempfile::TempDir;

/// A project beside a file that it must not reach.
fn project() -> (TempDir, Fence) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/code.rs"), "code").unwrap();
    fs::write(dir.path().join("outside"), "outside").unwrap();
    let fence = Fence::new(&root, Path::new("/nonexistent")).unwrap();
    (dir, fence)
}

fn read(fence: &Fence, path: &str) -> Result<String, FenceError> {
    let mut text = String::new();
    fence.open(path)?.read_to_string(&mut text).unwrap();
    Ok(text)
}

#[track_caller]
fn assert_refused(fence: &Fence, path: &str) {
    let read = read(fence, path);
    assert!(matches!(read, Err(FenceError::Refused { .. })), "{read:?}");
    let written = fence.replace(path, b"changed");
    let refused = matches!(written, Err(FenceError::Refused { .. }));
    assert!(refused, "writing {path}: {written:?}");
}

#[test]
fn files_inside_can_be_used() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    let absolute = root.join("src/code.rs").display().to_string();
    for path in ["src/code.rs", "./src/../src/code.rs", &absolute] {
        assert_eq!(read(&fence, path).unwrap(), "code", "{path}");
    }
    fs::set_permissions(&absolute, fs::Permissions::from_mode(0o750)).unwrap();
    fence.replace("src/code.rs", b"new").unwrap();
    fence.replace("src/more.rs", b"more").unwrap();
    assert_eq!(read(&fence, "src/code.rs").unwrap(), "new");
    assert_eq!(read(&fence, "src/more.rs").unwrap(), "more");
    let mode = fs::metadata(&absolute).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o750, "it is no longer executable");
    let left = fs::read_dir(root.join("src")).unwrap().count();
    assert_eq!(left, 2, "a temporary file was left behind");
    let missing = read(&fence, "nothing");
    assert!(
        matches!(missing, Err(FenceError::Failed { .. })),
        "{missing:?}"
    );
}

#[test]
fn a_path_that_climbs_out_is_refused() {
    let (dir, fence) = project();
    for path in [
        "../../etc/passwd",
        "../outside",
        "src/../../outside",
        "..",
        "/etc/passwd",
    ] {
        assert_refused(&fence, path);
    }
    assert_refused(&fence, &dir.path().join("outside").display().to_string());
    // The same beginning does not make it the same folder.
    fs::create_dir(dir.path().join("project-two")).unwrap();
    let near = dir.path().join("project-two/file").display().to_string();
    assert_refused(&fence, &near);
    let kept = fs::read_to_string(dir.path().join("outside")).unwrap();
    assert_eq!(kept, "outside");
}

#[test]
fn a_link_that_leads_out_is_refused() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    symlink(dir.path().join("outside"), root.join("absolute")).unwrap();
    symlink("../outside", root.join("relative")).unwrap();
    symlink(dir.path(), root.join("folder")).unwrap();
    symlink("absolute", root.join("twice")).unwrap();
    symlink("/proc/self/root/etc/passwd", root.join("magic")).unwrap();
    for path in ["absolute", "relative", "folder/outside", "twice", "magic"] {
        assert_refused(&fence, path);
    }
    let kept = fs::read_to_string(dir.path().join("outside")).unwrap();
    assert_eq!(kept, "outside");
    // One that stays inside can be read.
    symlink("src/code.rs", root.join("inside")).unwrap();
    assert_eq!(read(&fence, "inside").unwrap(), "code");
}

/// Checking a path first and using it afterwards leaves a moment to exchange it.
#[test]
fn a_link_that_changes_all_the_time_never_leads_out() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    fs::write(root.join("src/outside"), "inside").unwrap();
    let exchange = || {
        for target in ["src", ".."] {
            let _ = fs::remove_file(root.join("new"));
            symlink(target, root.join("new")).unwrap();
            fs::rename(root.join("new"), root.join("place")).unwrap();
        }
    };
    while_changing(exchange, || {
        let mut worked = 0;
        for _ in 0..3000 {
            if let Ok(text) = read(&fence, "place/outside") {
                assert_eq!(text, "inside");
                worked += 1;
            }
            let _ = fence.replace("place/outside", b"inside");
        }
        assert!(worked > 0, "it never led inside, so this proves nothing");
    });
    let kept = fs::read_to_string(dir.path().join("outside")).unwrap();
    assert_eq!(kept, "outside", "it was written outside");
}

#[test]
fn a_home_directory_shortcut_is_refused() {
    let (_dir, fence) = project();
    for path in ["~", "~/.ssh/id_ed25519", "~root/.profile"] {
        assert_refused(&fence, path);
    }
}

#[test]
fn a_windows_device_path_is_refused() {
    let (_dir, fence) = project();
    for path in [
        r"\\.\PhysicalDrive0",
        r"\\?\C:\Windows",
        r"\\server\share",
        r"C:\Windows\win.ini",
        "c:/Windows/win.ini",
        "NUL",
        "src/con",
        "aux.txt",
        "COM1",
        "lpt9.log",
    ] {
        assert_refused(&fence, path);
    }
}

#[test]
fn private_files_are_refused_under_any_name() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    for file in [
        ".env",
        ".rizy/policy.toml",
        ".git/config",
        ".git/hooks/pre-commit",
    ] {
        fs::create_dir_all(root.join(file).parent().unwrap()).unwrap();
        fs::write(root.join(file), "private").unwrap();
    }
    symlink(".env", root.join("innocent")).unwrap();
    symlink(".rizy", root.join("folder")).unwrap();
    for path in [
        ".env",
        "src/../.env",
        "innocent",
        ".rizy/policy.toml",
        "folder/policy.toml",
        ".git/hooks/pre-commit",
    ] {
        assert_refused(&fence, path);
    }
    // As in the sandbox, git's own files can be read but not changed.
    assert_eq!(read(&fence, ".git/config").unwrap(), "private");
    assert!(fence.replace(".git/config", b"changed").is_err());
    // Nor may a private file be created where there was none.
    assert!(fence.replace("src/.env", b"new").is_err());
    let kept = fs::read_to_string(root.join(".git/config")).unwrap();
    assert_eq!(kept, "private");
}

/// Runs `change` all the time while `work` runs once.
fn while_changing(change: impl Fn() + Sync, work: impl FnOnce()) {
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let changing = scope.spawn(|| {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                change();
            }
        });
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work));
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        changing.join().unwrap();
        if let Err(panic) = done {
            std::panic::resume_unwind(panic);
        }
    });
}

/// Editors save by putting a new file in the place of the old one, which then has no name.
#[test]
fn a_private_file_that_is_being_saved_stays_private() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    fs::write(root.join(".env"), "private").unwrap();
    fs::write(root.join("notes"), "notes").unwrap();
    // The second name keeps the replaced file alive.
    let save = |name: &str| {
        let (new, kept) = (root.join("new"), root.join("kept.env"));
        fs::write(&new, name).unwrap();
        let _ = fs::remove_file(&kept);
        let _ = fs::hard_link(root.join(name), &kept);
        fs::rename(&new, root.join(name)).unwrap();
    };
    while_changing(
        || save(".env"),
        || {
            for _ in 0..20_000 {
                let read = read(&fence, ".env");
                assert!(read.is_err(), "{read:?}");
            }
        },
    );
    // An ordinary file can still be read meanwhile.
    while_changing(
        || save("notes"),
        || {
            for _ in 0..2000 {
                assert_eq!(read(&fence, "notes").unwrap(), "notes");
            }
        },
    );
}

#[test]
fn new_content_is_never_more_readable_than_the_old() {
    let (dir, fence) = project();
    let root = dir.path().join("project");
    fs::write(root.join("mine"), "old").unwrap();
    fs::set_permissions(root.join("mine"), fs::Permissions::from_mode(0o600)).unwrap();
    let (seen, open) = (
        std::sync::atomic::AtomicU32::new(0),
        std::sync::Mutex::new(None),
    );
    let look = || {
        for entry in fs::read_dir(&root).unwrap().flatten() {
            if entry.file_name().to_string_lossy().ends_with(".tmp") {
                let Ok(file) = entry.metadata() else { continue };
                seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if file.permissions().mode() & 0o077 != 0 {
                    *open.lock().unwrap() = Some(file.permissions().mode());
                }
            }
        }
    };
    let content = vec![b'x'; 4 << 20];
    while_changing(look, || {
        for _ in 0..20 {
            fence.replace("mine", &content).unwrap();
        }
    });
    let seen = seen.into_inner();
    assert!(
        seen > 0,
        "the new file was never seen, so this proves nothing"
    );
    assert_eq!(open.into_inner().unwrap(), None, "others could read it");
}

/// Opening a pipe would wait for ever, and a device can do anything.
#[test]
fn only_ordinary_files_can_be_used() {
    let (dir, fence) = project();
    let pipe = dir.path().join("project/pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    assert_refused(&fence, "pipe");
    assert_refused(&fence, "src");
}

#[test]
fn some_folders_cannot_be_fenced() {
    let home = tempfile::tempdir().unwrap();
    fs::create_dir(home.path().join(".ssh")).unwrap();
    let ssh = home.path().join(".ssh");
    for root in [Path::new("/"), Path::new("/proc"), home.path(), &ssh] {
        assert!(Fence::new(root, home.path()).is_err(), "{root:?}");
    }
}
