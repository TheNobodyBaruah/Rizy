//! Turning the files a program may touch into what its sandbox shows (FR-6.3).

use crate::Credentials;
use harness_types::Command;
use rustix::{
    fs::{CWD, Mode, OFlags, ResolveFlags, fstatfs, openat2, statfs},
    io::Errno,
};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd},
        unix::fs::{FileTypeExt, MetadataExt},
    },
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

/// What bubblewrap has to show, and the files it shows. They were opened when they were checked, so
/// that nothing can take their place afterwards.
#[derive(Debug, Default)]
pub struct Shown {
    pub options: Vec<OsString>,
    pub open: Vec<OwnedFd>,
    /// The same in words, for a virtual machine: where the program starts,
    pub folder: PathBuf,
    /// what it may read or also change,
    pub grants: Vec<(PathBuf, bool)>,
    /// and what inside of that nobody can change.
    pub fixed: Vec<PathBuf>,
}

impl Shown {
    fn add(&mut self, parts: &[&OsStr]) {
        self.options.extend(parts.iter().map(OsString::from));
    }

    fn bind(&mut self, file: OwnedFd, writable: bool, place: &Path) {
        let option = if writable {
            "--bind-fd"
        } else {
            "--ro-bind-fd"
        };
        let number = file.as_raw_fd().to_string();
        self.add(&[option.as_ref(), number.as_ref(), place.as_ref()]);
        self.open.push(file);
    }

    fn hide(&mut self, place: &Path) {
        self.add(&["--ro-bind".as_ref(), "/dev/null".as_ref(), place.as_ref()]);
    }
}

/// Makes the files that a program was granted appear in its sandbox.
pub fn show(command: &Command, home: &Path) -> Result<Shown, String> {
    let home = home.canonicalize().unwrap_or_else(|_| home.into());
    // By path, so that a folder comes before what is in it. Writing outranks reading.
    let mut grants = BTreeMap::new();
    for (paths, writable) in [(&command.reads, false), (&command.writes, true)] {
        for path in paths {
            let (path, file) = allowed(path, &home)?;
            grants.insert(path, (file, writable));
        }
    }
    let (mut masks, mut frozen) = (BTreeMap::new(), BTreeMap::new());
    for (path, (file, _)) in &grants {
        let mut found = BTreeMap::new();
        find(&place_of(file.as_fd()), path, &home, DEPTH, &mut found);
        for (inner, mask) in &found {
            if matches!(mask, Mask::Frozen) {
                let below = inner.strip_prefix(path).unwrap_or(inner);
                let how = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
                let opened = open(file.as_fd(), below, OFlags::PATH, how);
                let opened = opened.map_err(|error| cannot_use(inner, error))?;
                frozen.insert(inner.clone(), opened);
            }
        }
        masks.extend(found);
    }
    let folder = match &command.folder {
        Some(folder) => {
            let folder = real(folder)?;
            if !grants.keys().any(|grant| folder.starts_with(grant)) {
                let folder = folder.display();
                return Err(format!("it cannot start in {folder}, which it may not see"));
            }
            Some(folder)
        }
        None => {
            let first = command.writes.iter().chain(&command.reads);
            let mut first = first.filter_map(|path| real(path).ok());
            first.find(|path| path.is_dir())
        }
    };
    let mut shown = Shown {
        fixed: masks.keys().cloned().collect(),
        ..Shown::default()
    };
    for (path, (file, writable)) in grants {
        shown.grants.push((path.clone(), writable));
        shown.bind(file, writable, &path);
    }
    for (path, mask) in &masks {
        let place = path.as_os_str();
        match mask {
            Mask::Frozen => {
                if let Some(file) = frozen.remove(path) {
                    shown.bind(file, false, path);
                }
            }
            Mask::Folder => {
                shown.add(&["--tmpfs".as_ref(), place, "--remount-ro".as_ref(), place]);
            }
            Mask::File => shown.hide(path),
        }
    }
    let folder = folder.unwrap_or_else(|| "/tmp".into());
    shown.add(&["--chdir".as_ref(), folder.as_ref()]);
    shown.folder = folder;
    Ok(shown)
}

/// Adds the credentials that the user turned on, for a sandbox whose home folder is `inside`. They
/// cannot be changed there.
pub fn show_credentials(
    credentials: &Credentials,
    home: &Path,
    inside: &Path,
    shown: &mut Shown,
) -> Result<(), String> {
    for (file, name) in credentials.files() {
        let turned_on = format!("{name} is turned on in your settings, but");
        let source = home.join(file).canonicalize();
        let source = source.map_err(|error| format!("{turned_on} cannot be read: {error}"))?;
        let own = home.canonicalize().map(|home| home.join(".rizy"));
        if own.is_ok_and(|own| source.starts_with(&own) || own.starts_with(&source)) {
            return Err(format!("{turned_on} it leads to Rizy's own settings"));
        }
        let opened = pinned(&source).map_err(|error| format!("{turned_on} {error}"))?;
        let sockets = sockets(&place_of(opened.as_fd()));
        let place = inside.join(file);
        shown.bind(opened, false, &place);
        for socket in sockets {
            shown.hide(&place.join(socket));
        }
    }
    for (name, value) in credentials.variables()? {
        shown.add(&["--setenv".as_ref(), name.as_ref(), &value]);
    }
    Ok(())
}

/// Opens a file below `folder`, as far as `how` allows.
pub fn open(
    folder: BorrowedFd<'_>,
    path: &Path,
    flags: OFlags,
    how: ResolveFlags,
) -> Result<OwnedFd, Errno> {
    let flags = flags | OFlags::CLOEXEC;
    // The kernel gives up if something was moved meanwhile. That is rare, unless on purpose.
    for _ in 0..100 {
        match openat2(folder, path, flags, Mode::empty(), how) {
            Err(Errno::AGAIN) => {}
            other => return other,
        }
    }
    Err(Errno::AGAIN)
}

/// Opens a path in which there are no links any more.
fn pinned(path: &Path) -> Result<OwnedFd, String> {
    let how = ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
    open(CWD, path, OFlags::PATH, how).map_err(|error| cannot_use(path, error))
}

/// Where an open folder can be looked into, wherever it was moved.
pub fn place_of(file: BorrowedFd<'_>) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

fn cannot_use(path: &Path, error: impl std::fmt::Display) -> String {
    format!("{} cannot be used: {error}", path.display())
}

/// Where a path really leads.
fn real(path: &Path) -> Result<PathBuf, String> {
    path.canonicalize().map_err(|error| cannot_use(path, error))
}

/// Finds out where a path really leads, and opens that unless it is off limits.
pub fn allowed(path: &Path, home: &Path) -> Result<(PathBuf, OwnedFd), String> {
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
    if path
        .ancestors()
        .any(|part| mask(part, true, home).is_some())
    {
        return Err(format!("{} is private", path.display()));
    }
    let file = pinned(&path)?;
    if !fstatfs(&file).is_ok_and(|system| has_exact_names(system.f_type)) {
        let path = path.display();
        return Err(format!(
            "{path} is on a drive where private files cannot be hidden, such as a Windows drive"
        ));
    }
    Ok((path, file))
}

fn has_exact_names(system: impl Into<i128>) -> bool {
    let system = system.into();
    EXACT_NAMES.iter().any(|known| i128::from(*known) == system)
}

/// How something private is kept from a program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mask {
    /// It can be read but not changed.
    Frozen,
    /// An empty folder is shown.
    Folder,
    /// An empty file is shown.
    File,
}

/// What to do about a path, going by its name.
pub fn mask(path: &Path, is_folder: bool, home: &Path) -> Option<Mask> {
    let name = path.file_name()?.to_str()?;
    if FROZEN.contains(&name) {
        return Some(Mask::Frozen);
    }
    let at_home = path.strip_prefix(home).ok().and_then(Path::to_str);
    let private = PRIVATE.contains(&name)
        || name == ".env"
        || name.starts_with(".env.")
        || at_home.is_some_and(|place| PRIVATE_AT_HOME.contains(&place));
    private.then_some(match is_folder {
        true => Mask::Folder,
        false => Mask::File,
    })
}

/// Looks for private things inside a folder, which is found at `at` and called `folder`. Links are
/// not followed: what they lead to is not in the sandbox unless it was granted as well.
fn find(at: &Path, folder: &Path, home: &Path, depth: usize, found: &mut BTreeMap<PathBuf, Mask>) {
    let device = |path: &Path| fs::metadata(path).map(|file| file.dev()).ok();
    let own_device = device(at);
    // What cannot be listed cannot be read by the program either, since it is the same user.
    for entry in fs::read_dir(at).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let (at, path) = (entry.path(), folder.join(entry.file_name()));
        if kind.is_symlink() {
            continue;
        }
        // A socket can lead to a program outside, such as the user's terminal.
        if kind.is_socket() {
            found.insert(path, Mask::File);
            continue;
        }
        // Another drive can be mounted here.
        if kind.is_dir()
            && device(&at) != own_device
            && !statfs(&at).is_ok_and(|system| has_exact_names(system.f_type))
        {
            found.insert(path, Mask::Folder);
            continue;
        }
        if let Some(mask) = mask(&path, kind.is_dir(), home) {
            if mask == Mask::Frozen && kind.is_dir() {
                hooks(&at, &path, found);
            }
            found.insert(path, mask);
        } else if kind.is_dir() && depth > 1 {
            let is_generated = |name: &str| GENERATED.contains(&name);
            if !entry.file_name().to_str().is_some_and(is_generated) {
                find(&at, &path, home, depth - 1, found);
            }
        }
    }
}

/// The hooks of a repository and of the repositories it contains, whose names can have several
/// parts.
fn hooks(at: &Path, git: &Path, found: &mut BTreeMap<PathBuf, Mask>) {
    for entry in fs::read_dir(at).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = git.join(entry.file_name());
        match entry.file_name().to_str() {
            Some("hooks") => {
                found.insert(path, Mask::Folder);
            }
            Some("objects" | "refs" | "logs") => {}
            _ => hooks(&entry.path(), &path, found),
        }
    }
}

/// Sockets inside a folder, relative to it. They lead to programs outside the sandbox.
fn sockets(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = PathBuf::from(entry.file_name());
        if kind.is_dir() {
            let inner = sockets(&entry.path());
            found.extend(inner.iter().map(|socket| name.join(socket)));
        } else if !kind.is_file() && !kind.is_symlink() {
            found.push(name);
        }
    }
    found
}
