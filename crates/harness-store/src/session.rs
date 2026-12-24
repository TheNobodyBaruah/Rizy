use crate::{StoreError, error::io_error};
use harness_types::Id;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

const FORMAT: &str = "rizy.session/";
const VERSION: u32 = 1;

/// The first line of the file.
#[derive(Serialize, Deserialize)]
struct Header {
    schema: String,
    session: Id,
}

/// One record. On disk its data stands beside `id` and `parent`, so it cannot use those names.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry<T> {
    /// Identifies it within the session.
    pub id: Id,
    /// What it follows. Several entries with one parent are branches.
    pub parent: Option<Id>,
    /// What it says.
    #[serde(flatten)]
    pub data: T,
}

/// A tree of records in a file with one record per line (FR-4.1). Lines are only ever added, and
/// one process at a time can have the file open.
#[derive(Debug)]
pub struct Session<T> {
    id: Id,
    path: PathBuf,
    file: File,
    entries: Vec<Entry<T>>,
    positions: HashMap<Id, usize>,
    damaged: Vec<usize>,
    /// The file does not end with a line break, so the next entry must start with one.
    torn: bool,
    broken: bool,
}

impl<T: Clone + Serialize + DeserializeOwned> Session<T> {
    /// Starts a session in a new file that only its owner can read.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if the file exists or cannot be written.
    pub fn create(path: &Path) -> Result<Self, StoreError> {
        let fail = |source| io_error(path, source);
        if let Some(folder) = path
            .parent()
            .filter(|folder| !folder.as_os_str().is_empty())
        {
            create_folder(folder).map_err(fail)?;
        }
        let mut options = OpenOptions::new();
        options.read(true).append(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let file = options.open(path).map_err(fail)?;
        lock(&file, path)?;
        let id = Id::generate();
        let mut session = Self {
            id,
            path: path.into(),
            file,
            entries: Vec::new(),
            positions: HashMap::new(),
            damaged: Vec::new(),
            torn: false,
            broken: false,
        };
        let schema = format!("{FORMAT}{VERSION}");
        session.write(serde_json::to_vec(&Header {
            schema,
            session: id,
        })?)?;
        Ok(session)
    }

    /// Opens a session. Lines that cannot be read are skipped and listed in
    /// [`Self::damaged_lines`]; the file is not changed.
    ///
    /// # Errors
    /// Returns [`StoreError`] if the file is missing, in use, or not a session this version can
    /// read.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        let fail = |source| io_error(path, source);
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .open(path)
            .map_err(fail)?;
        lock(&file, path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(fail)?;
        let mut lines = bytes.split(|byte| *byte == b'\n');
        let id = check_header(lines.next().unwrap_or_default(), path)?;
        let mut session = Self {
            id,
            path: path.into(),
            file,
            entries: Vec::new(),
            positions: HashMap::new(),
            damaged: Vec::new(),
            torn: bytes.last() != Some(&b'\n'),
            broken: false,
        };
        for (number, line) in (2..).zip(lines) {
            if line.is_empty() {
                continue;
            }
            match serde_json::from_slice::<Entry<T>>(line) {
                Ok(entry) if !session.positions.contains_key(&entry.id) => session.adopt(entry),
                _ => session.damaged.push(number),
            }
        }
        Ok(session)
    }

    /// The session's identifier.
    #[must_use]
    pub fn id(&self) -> Id {
        self.id
    }

    /// Every entry of every branch, in the order they were written.
    #[must_use]
    pub fn entries(&self) -> &[Entry<T>] {
        &self.entries
    }

    /// Lines that could not be read, counted from 1.
    #[must_use]
    pub fn damaged_lines(&self) -> &[usize] {
        &self.damaged
    }

    /// Adds an entry after `parent`. Once this returns, the entry survives a crash.
    ///
    /// # Errors
    /// Returns [`StoreError`] if `parent` is unknown or the entry could not be written. After a
    /// failed write the session accepts nothing more.
    pub fn append(&mut self, parent: Option<Id>, data: T) -> Result<Id, StoreError> {
        if let Some(parent) = parent.filter(|parent| !self.positions.contains_key(parent)) {
            return Err(StoreError::UnknownEntry(parent));
        }
        let id = Id::generate();
        let entry = Entry { id, parent, data };
        self.write(serde_json::to_vec(&entry)?)?;
        self.adopt(entry);
        Ok(id)
    }

    /// The entries from the root to `id`.
    ///
    /// # Errors
    /// Returns [`StoreError::UnknownEntry`] if there is no such entry.
    pub fn path_to(&self, id: Id) -> Result<Vec<&Entry<T>>, StoreError> {
        let mut path = Vec::new();
        let mut next = Some(id);
        while let Some(id) = next {
            let position = self
                .positions
                .get(&id)
                .ok_or(StoreError::UnknownEntry(id))?;
            let entry = &self.entries[*position];
            path.push(entry);
            next = entry.parent;
        }
        path.reverse();
        Ok(path)
    }

    fn adopt(&mut self, mut entry: Entry<T>) {
        // Its parent's line is damaged. What came before that line is the closest there is, and
        // better than losing the whole conversation up to here.
        if entry
            .parent
            .is_some_and(|parent| !self.positions.contains_key(&parent))
        {
            entry.parent = self.entries.last().map(|entry| entry.id);
        }
        self.positions.insert(entry.id, self.entries.len());
        self.entries.push(entry);
    }

    fn write(&mut self, mut line: Vec<u8>) -> Result<(), StoreError> {
        if self.broken {
            return Err(StoreError::Broken {
                path: self.path.clone(),
            });
        }
        line.push(b'\n');
        if self.torn {
            line.insert(0, b'\n');
        }
        self.broken = true;
        let written = self
            .file
            .write_all(&line)
            .and_then(|()| self.file.sync_data());
        written.map_err(|source| io_error(&self.path, source))?;
        (self.broken, self.torn) = (false, false);
        Ok(())
    }
}

fn check_header(line: &[u8], path: &Path) -> Result<Id, StoreError> {
    let unknown = || StoreError::NotASession { path: path.into() };
    let header: Header = serde_json::from_slice(line).map_err(|_| unknown())?;
    let version = header
        .schema
        .strip_prefix(FORMAT)
        .and_then(|version| version.parse().ok());
    match version {
        Some(1..=VERSION) => Ok(header.session),
        Some(0) | None => Err(unknown()),
        Some(_) => Err(StoreError::NewerVersion {
            path: path.into(),
            found: header.schema,
        }),
    }
}

/// The lock ends with the process, however that ends. A program that this process is starting
/// holds a copy of the lock for a moment, so one that is taken is tried again for a while.
fn lock(file: &File, path: &Path) -> Result<(), StoreError> {
    for _ in 0..20 {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(10)),
            Err(TryLockError::Error(source)) => return Err(io_error(path, source)),
        }
    }
    Err(StoreError::InUse { path: path.into() })
}

/// Creates a folder, and those above it, into which only the owner can look.
///
/// # Errors
/// Fails if that is impossible. A folder that exists stays as it is.
pub fn create_folder(folder: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)
}
