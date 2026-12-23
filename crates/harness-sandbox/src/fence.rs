//! Keeping file operations inside one folder (FR-6.2).

use crate::{
    FenceError, Folder,
    grants::{Mask, allowed, mask, open, place_of},
};
use harness_types::Id;
use rustix::{
    fs::{
        AtFlags, CWD, FileType, Mode, OFlags, ResolveFlags, fchmod, fstat, openat, renameat,
        statat, unlinkat,
    },
    io::Errno,
};
use std::{
    fs::{self, File},
    io::Write,
    os::fd::{AsFd, OwnedFd},
    path::{Component, Path, PathBuf},
};

/// Names that are devices on Windows, whatever comes after a dot.
const WINDOWS_DEVICES: &[&str] = &["con", "prn", "aux", "nul"];

/// A folder that no path leads out of.
///
/// Paths are not checked first and used later, because someone could exchange a link in between.
/// The kernel resolves each path inside the open folder and refuses to leave it.
#[derive(Debug)]
pub struct Fence {
    root: PathBuf,
    folder: OwnedFd,
    home: PathBuf,
}

/// Why a path is not used, before anything is known about who asked.
enum Problem {
    Refused(String),
    Failed(String),
}

impl Problem {
    fn refused(reason: &str) -> Self {
        Self::Refused(reason.into())
    }

    fn at(self, path: &str) -> FenceError {
        let path = path.into();
        match self {
            Self::Refused(reason) => FenceError::Refused { path, reason },
            Self::Failed(reason) => FenceError::Failed { path, reason },
        }
    }
}

impl From<Errno> for Problem {
    fn from(error: Errno) -> Self {
        match error {
            Errno::XDEV | Errno::LOOP => Self::refused("it leads out of the folder"),
            _ => Self::Failed(error.to_string()),
        }
    }
}

impl From<std::io::Error> for Problem {
    fn from(error: std::io::Error) -> Self {
        Self::Failed(error.to_string())
    }
}

const INSIDE: ResolveFlags = ResolveFlags::BENEATH
    .union(ResolveFlags::NO_MAGICLINKS)
    // Another drive can follow other rules, such as several names for one file.
    .union(ResolveFlags::NO_XDEV);

impl Fence {
    /// Fences in `root`. Credentials in the user's `home` folder stay off limits.
    ///
    /// # Errors
    /// Returns [`FenceError`] for a folder that no tool may use, such as the home folder itself.
    pub fn new(root: &Path, home: &Path) -> Result<Self, FenceError> {
        let shown = root.display().to_string();
        let home = home.canonicalize().unwrap_or_else(|_| home.into());
        let found = allowed(root, &home);
        let (root, folder) = found.map_err(|reason| Problem::Refused(reason).at(&shown))?;
        let kind = fstat(&folder).map(|file| FileType::from_raw_mode(file.st_mode));
        if kind != Ok(FileType::Directory) {
            return Err(Problem::refused("it is not a folder").at(&shown));
        }
        Ok(Self { root, folder, home })
    }

    /// Opens a file for reading. The path is relative to the folder, or absolute and inside it.
    ///
    /// # Errors
    /// Returns [`FenceError`] if the path is off limits or the file cannot be opened.
    pub fn open(&self, path: &str) -> Result<File, FenceError> {
        self.read(path).map_err(|problem| problem.at(path))
    }

    /// Creates a file or replaces all of its content, in one step. Its permissions stay.
    ///
    /// # Errors
    /// Returns [`FenceError`] if the path is off limits or the file cannot be written.
    pub fn replace(&self, path: &str, content: &[u8]) -> Result<(), FenceError> {
        self.write(path, content)
            .map_err(|problem| problem.at(path))
    }

    fn read(&self, path: &str) -> Result<File, Problem> {
        let path = self.relative(path)?;
        // Without waiting, or a pipe could hold the agent up for ever.
        let flags = OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY;
        let (file, real) = self.open_named(&path, flags)?;
        if FileType::from_raw_mode(fstat(&file)?.st_mode) != FileType::RegularFile {
            return Err(Problem::refused("it is not an ordinary file"));
        }
        let in_git = |part: &Path| mask(part, true, &self.home) == Some(Mask::Frozen);
        for part in self.parts(&real) {
            let is_hook = part.ends_with("hooks") && part.ancestors().skip(1).any(in_git);
            let is_private = !in_git(part) && mask(part, true, &self.home).is_some();
            if is_private || is_hook {
                return Err(Problem::refused("it is private"));
            }
        }
        Ok(file.into())
    }

    fn write(&self, path: &str, content: &[u8]) -> Result<(), Problem> {
        let path = self.relative(path)?;
        let Some(Component::Normal(name)) = path.components().next_back() else {
            return Err(Problem::refused("it does not name a file"));
        };
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let flags = OFlags::PATH | OFlags::DIRECTORY;
        let (parent, real) = self.open_named(parent, flags)?;
        let real = real.join(name);
        if self
            .parts(&real)
            .any(|part| mask(part, true, &self.home).is_some())
        {
            return Err(Problem::refused("it is private"));
        }
        let mode = match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(old) => match FileType::from_raw_mode(old.st_mode) {
                FileType::RegularFile => Some(Mode::from_raw_mode(old.st_mode)),
                FileType::Symlink => return Err(Problem::refused("it is a link")),
                _ => return Err(Problem::refused("it is not an ordinary file")),
            },
            Err(Errno::NOENT) => None,
            Err(error) => return Err(error.into()),
        };
        let temporary = format!(".rizy-{}.tmp", Id::generate());
        let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
        // From the start no one can read it who could not read the old one.
        let first = mode.unwrap_or(Mode::from_raw_mode(0o666));
        let new = openat(&parent, &temporary, flags, first)?;
        let mut new = File::from(new);
        let mut finish = || -> Result<(), Problem> {
            if let Some(mode) = mode {
                fchmod(&new, mode)?;
            }
            new.write_all(content)?;
            new.sync_all()?;
            Ok(renameat(&parent, &temporary, &parent, name)?)
        };
        finish().inspect_err(|_| {
            let _ = unlinkat(&parent, &temporary, AtFlags::empty());
        })
    }

    /// Rejects what can be judged by the text alone, with a reason that helps. What is left is
    /// only safe because the kernel resolves it inside the folder.
    fn relative(&self, path: &str) -> Result<PathBuf, Problem> {
        if path.starts_with('~') {
            let reason = "shortcuts for home folders are not supported";
            return Err(Problem::refused(reason));
        }
        let mut start = path.chars();
        let has_drive = start.next().is_some_and(|c| c.is_ascii_alphabetic());
        let has_drive = has_drive && start.next() == Some(':');
        let is_device = |part: &str| {
            let name = part.split('.').next().unwrap_or_default().trim_end();
            let name = name.to_ascii_lowercase();
            let numbered = name.strip_prefix("com").or(name.strip_prefix("lpt"));
            let is_numbered = |n: &str| n.len() == 1 && n.chars().all(|c| c.is_ascii_digit());
            WINDOWS_DEVICES.contains(&&*name) || numbered.is_some_and(is_numbered)
        };
        if has_drive || path.starts_with(r"\\") || path.split(['/', '\\']).any(is_device) {
            return Err(Problem::refused("it names a device or drive of Windows"));
        }
        let path = Path::new(path);
        let path = match path.is_absolute() {
            true => path.strip_prefix(&self.root).ok(),
            false => Some(path),
        };
        let path = path.ok_or_else(|| Problem::refused("it is outside the folder"))?;
        let mut depth = 0_usize;
        for part in path.components() {
            depth = match part {
                Component::Normal(_) => Some(depth + 1),
                Component::ParentDir => depth.checked_sub(1),
                _ => Some(depth),
            }
            .ok_or_else(|| Problem::refused("it is outside the folder"))?;
        }
        if depth == 0 {
            return Err(Problem::refused("it does not name a file"));
        }
        Ok(path.into())
    }

    /// Opens something and finds out what it is really called, without links. If it was replaced
    /// just then, the old one has no name to judge it by, so this tries again.
    fn open_named(&self, path: &Path, flags: OFlags) -> Result<(OwnedFd, PathBuf), Problem> {
        for _ in 0..100 {
            let file = open(self.folder.as_fd(), path, flags, INSIDE)?;
            let real = fs::read_link(place_of(file.as_fd()))?;
            let about = fstat(&file)?;
            let is_same = statat(CWD, &real, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|named| (named.st_dev, named.st_ino) == (about.st_dev, about.st_ino));
            if is_same {
                return match real.starts_with(&self.root) {
                    true => Ok((file, real)),
                    false => Err(Problem::refused("it is outside the folder")),
                };
            }
        }
        Err(Problem::Failed("it is being replaced all the time".into()))
    }

    /// The path and every folder above it, up to the root of the fence.
    fn parts<'a>(&'a self, path: &'a Path) -> impl Iterator<Item = &'a Path> {
        path.ancestors().take_while(move |part| *part != self.root)
    }
}

impl Folder for Fence {
    fn open(&self, path: &str) -> Result<File, FenceError> {
        Self::open(self, path)
    }

    fn replace(&self, path: &str, content: &[u8]) -> Result<(), FenceError> {
        Self::replace(self, path, content)
    }
}
