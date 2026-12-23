//! Turning the files a program may touch into what its sandbox shows (FR-6.3).

use harness_types::Command;
use rustix::fs::statfs;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::{Path, PathBuf},
};

/// Places that lead out of a sandbox: devices, other processes, and sockets of services.
const SYSTEM: &[&str] = &["/proc", "/sys", "/dev", "/run", "/init", "/mnt/wslg"];

/// Names that hold credentials or settings that decide what runs outside the sandbox.
const PRIVATE: &[&str] = &[
    ".ssh",
    ".aws",
    ".azure",
    ".gnupg",
    ".kube",
    ".docker",
    ".rizy",
    ".claude",
    ".terraform.d",
    ".terraformrc",
    ".vault-token",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
];

/// The same, but only in these places of the user's home folder.
const PRIVATE_AT_HOME: &[&str] = &[".config", ".cargo/credentials.toml", ".cargo/credentials"];

/// Folders with programs that git runs, which may be seen but not changed.
const FROZEN: &[&str] = &[".git", ".husky"];

/// File systems on which a file has one name: ext4, tmpfs, btrfs, xfs, overlayfs, zfs, f2fs and
/// bcachefs. On a Windows drive `.ENV` and `ENV~1` can both be `.env`, so hiding a name there
/// hides nothing.
const EXACT_NAMES: &[u32] = &[
    0xEF53,
    0x0102_1994,
    0x9123_683E,
    0x5846_5342,
    0x794C_7630,
    0x2FC1_2FC1,
    0xF2F5_2010,
    0xCA45_1A4E,
];

/// How deep inside a granted folder private files are looked for.
const DEPTH: usize = 6;

/// Folders that are large and hold only what tools made.
const GENERATED: &[&str] = &["target", "node_modules"];

/// The options that make a program's files appear in its sandbox.
pub fn options(command: &Command, home: &Path) -> Result<Vec<OsString>, String> {
    let home = home.canonicalize().unwrap_or_else(|_| home.into());
    // By path, so that a folder comes before what is in it. Writing outranks reading.
    let mut grants = BTreeMap::new();
    for (paths, writable) in [(&command.reads, false), (&command.writes, true)] {
        for path in paths {
            grants.insert(allowed(path, &home)?, writable);
        }
    }
    let mut options = Vec::<OsString>::new();
    let mut add = |parts: &[&std::ffi::OsStr]| options.extend(parts.iter().map(OsString::from));
    for (path, writable) in &grants {
        let option = if *writable { "--bind" } else { "--ro-bind" };
        add(&[option.as_ref(), path.as_ref(), path.as_ref()]);
    }
    let mut masks = BTreeMap::new();
    for path in grants.keys() {
        find(path, &home, DEPTH, &mut masks);
    }
    for (path, mask) in &masks {
        let path = path.as_os_str();
        match mask {
            Mask::Frozen => add(&["--ro-bind".as_ref(), path, path]),
            Mask::Folder => add(&["--tmpfs".as_ref(), path, "--remount-ro".as_ref(), path]),
            Mask::File => add(&["--ro-bind".as_ref(), "/dev/null".as_ref(), path]),
        }
    }
    let first = command.writes.iter().chain(&command.reads);
    let folder = match &command.folder {
        Some(folder) => {
            let folder = real(folder)?;
            if !grants.keys().any(|grant| folder.starts_with(grant)) {
                let folder = folder.display();
                return Err(format!("it cannot start in {folder}, which it may not see"));
            }
            Some(folder)
        }
        None => first
            .filter_map(|path| real(path).ok())
            .find(|path| path.is_dir()),
    };
    let folder = folder.unwrap_or_else(|| "/tmp".into());
    add(&["--chdir".as_ref(), folder.as_ref()]);
    Ok(options)
}

/// Where a path really leads.
fn real(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize()
        .map_err(|error| format!("{} cannot be used: {error}", path.display()))
}

fn allowed(path: &Path, home: &Path) -> Result<PathBuf, String> {
    let path = real(path)?;
    let system = SYSTEM.iter().map(Path::new);
    let mut system = system.filter(|place| place.starts_with(&path) || path.starts_with(place));
    if system.next().is_some() || path == Path::new("/tmp") {
        return Err(format!("{} belongs to the system", path.display()));
    }
    if home.starts_with(&path) {
        let path = path.display();
        return Err(format!("{path} holds the settings of the user's programs"));
    }
    if !has_exact_names(&path) {
        let path = path.display();
        return Err(format!(
            "{path} is on a drive where private files cannot be hidden, such as a Windows drive"
        ));
    }
    let mut above = path.ancestors();
    if above.any(|part| mask(part, home).is_some()) {
        return Err(format!("{} is private", path.display()));
    }
    Ok(path)
}

fn has_exact_names(path: &Path) -> bool {
    let kind = statfs(path).map(|system| system.f_type);
    kind.is_ok_and(|kind| {
        EXACT_NAMES
            .iter()
            .any(|known| i128::from(*known) == i128::from(kind))
    })
}

/// How something private is kept from a program.
#[derive(Clone, Copy)]
enum Mask {
    /// It can be read but not changed.
    Frozen,
    /// An empty folder is shown.
    Folder,
    /// An empty file is shown.
    File,
}

/// What to do about a path, going by its name.
fn mask(path: &Path, home: &Path) -> Option<Mask> {
    let name = path.file_name()?.to_str()?;
    if FROZEN.contains(&name) {
        return Some(Mask::Frozen);
    }
    let at_home = path.strip_prefix(home).ok().and_then(Path::to_str);
    let private = PRIVATE.contains(&name)
        || name == ".env"
        || name.starts_with(".env.")
        || at_home.is_some_and(|place| PRIVATE_AT_HOME.contains(&place));
    private.then(|| match path.is_dir() {
        true => Mask::Folder,
        false => Mask::File,
    })
}

/// Looks for private things inside a folder. Links are not followed: what they lead to is not in
/// the sandbox unless it was granted as well.
fn find(folder: &Path, home: &Path, depth: usize, found: &mut BTreeMap<PathBuf, Mask>) {
    // What cannot be listed cannot be read by the program either, since it is the same user.
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_symlink() {
            continue;
        }
        // A socket can lead to a program outside, such as the user's terminal.
        if kind.is_socket() {
            found.insert(path, Mask::File);
            continue;
        }
        // Another drive can be mounted here.
        let device = |path: &Path| fs::metadata(path).map(|file| file.dev()).ok();
        if kind.is_dir() && device(&path) != device(folder) && !has_exact_names(&path) {
            found.insert(path, Mask::Folder);
            continue;
        }
        if let Some(mask) = mask(&path, home) {
            found.insert(path.clone(), mask);
            if matches!(mask, Mask::Frozen) && kind.is_dir() {
                hooks(&path, found);
            }
        } else if kind.is_dir() && depth > 1 {
            let is_generated = |name: &str| GENERATED.contains(&name);
            if !entry.file_name().to_str().is_some_and(is_generated) {
                find(&path, home, depth - 1, found);
            }
        }
    }
}

/// The hooks of a repository and of the repositories it contains, whose names can have several
/// parts.
fn hooks(git: &Path, found: &mut BTreeMap<PathBuf, Mask>) {
    for entry in fs::read_dir(git).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        match entry.file_name().to_str() {
            Some("hooks") => {
                found.insert(entry.path(), Mask::Folder);
            }
            Some("objects" | "refs" | "logs") => {}
            _ => hooks(&entry.path(), found),
        }
    }
}
