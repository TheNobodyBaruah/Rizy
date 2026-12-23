//! Asking before a project's own settings and code are used (FR-6.7).
//!
//! Trust is a consent, not a sandbox. It decides whether Rizy uses what a project brought along; it
//! does not limit what trusted code can do. That is the job of [`crate::Sandbox`].

use harness_types::ContentHash;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

/// The folder of a project that Rizy uses files from.
const FOLDER: &str = ".rizy";

/// Only the user names providers, because that decides where keys and prompts go (rule R7).
const NEVER: &str = "providers.toml";

/// More than this is not something a person can agree to.
const MOST_FILES: usize = 1000;

/// What a file in a project can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// It changes how Rizy works.
    Settings,
    /// It is read by a model.
    Prompt,
    /// It is run, or nobody knows what it is.
    Code,
}

/// One file, described without reading it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its path in the folder `.rizy`, with `/` between the parts. It was chosen by a stranger, so
    /// escape it before showing it.
    pub name: String,
    /// What it can do.
    pub kind: Kind,
    /// Its size.
    pub bytes: u64,
    modified: Option<SystemTime>,
}

/// What a project brings along for Rizy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Project {
    folder: PathBuf,
    items: Vec<Item>,
}

/// Why a project's files are not used.
#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    /// The project's files are not as they should be.
    #[error("{0}")]
    Unusable(String),
    /// The project changed while the user looked at it.
    #[error("{0} changed in the meantime")]
    Changed(String),
    /// Trusting a project does not include running its code.
    #[error("{0} is code, which needs a permission of its own")]
    NeedsFlag(String),
    /// No consent covers this.
    #[error("a project's {0} is never used: only your own settings can name providers")]
    Never(String),
    /// A file could not be read or written.
    #[error("{0}: {1}")]
    Io(PathBuf, io::Error),
}

fn failed(path: &Path) -> impl FnOnce(io::Error) -> TrustError {
    let path = path.to_owned();
    move |error| TrustError::Io(path, error)
}

impl Project {
    /// Lists what is in the project's folder `.rizy`, by name and size. No file is opened.
    ///
    /// # Errors
    /// Returns [`TrustError`] if the folder contains links or cannot be listed.
    pub fn inspect(folder: &Path) -> Result<Self, TrustError> {
        let folder = folder.canonicalize().map_err(failed(folder))?;
        let own = folder.join(FOLDER);
        let mut items = Vec::new();
        match fs::symlink_metadata(&own) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(TrustError::Io(own, error)),
            Ok(kind) if kind.is_dir() => list(&own, "", &mut items)?,
            Ok(_) => return Err(odd(&own)),
        }
        items.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Self { folder, items })
    }

    /// Everything there is, by name.
    #[must_use]
    pub fn items(&self) -> &[Item] {
        &self.items
    }

    /// Where the project is.
    #[must_use]
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    fn path(&self, name: &str) -> PathBuf {
        self.folder.join(FOLDER).join(name)
    }

    /// What each file contains right now.
    fn hashes(&self) -> Result<BTreeMap<String, ContentHash>, TrustError> {
        let hash = |item: &Item| {
            let path = self.path(&item.name);
            let file = fs::File::open(&path).map_err(failed(&path))?;
            let hash = ContentHash::of_reader(file).map_err(failed(&path))?;
            Ok((item.name.clone(), hash))
        };
        self.items.iter().map(hash).collect()
    }
}

fn odd(path: &Path) -> TrustError {
    let reason = "is a link or something else that is neither a file nor a folder";
    TrustError::Unusable(format!("{:?} {reason}", path.display().to_string()))
}

fn list(folder: &Path, prefix: &str, items: &mut Vec<Item>) -> Result<(), TrustError> {
    for entry in fs::read_dir(folder).map_err(failed(folder))? {
        let entry = entry.map_err(failed(folder))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_str().ok_or_else(|| odd(&path))?;
        let name = format!("{prefix}{name}");
        // Of the entry itself, not of what a link leads to.
        let about = entry.metadata().map_err(failed(&path))?;
        if about.is_dir() {
            list(&path, &format!("{name}/"), items)?;
        } else if about.is_file() {
            items.push(Item {
                kind: kind(&name),
                name,
                bytes: about.len(),
                modified: about.modified().ok(),
            });
        } else {
            return Err(odd(&path));
        }
        if items.len() > MOST_FILES {
            let folder = folder.display();
            let reason = format!("{folder} has more than {MOST_FILES} files");
            return Err(TrustError::Unusable(reason));
        }
    }
    Ok(())
}

/// Goes by the place and the ending. Anything unexpected counts as code.
fn kind(name: &str) -> Kind {
    let ending = Path::new(name)
        .extension()
        .and_then(|ending| ending.to_str());
    match (name.split_once('/'), ending) {
        (None, Some("toml")) => Kind::Settings,
        (Some(("skills" | "prompts", _)), Some("md")) => Kind::Prompt,
        _ => Kind::Code,
    }
}

/// What the user agreed to, and where.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Consent {
    folder: PathBuf,
    files: BTreeMap<String, ContentHash>,
}

/// Remembers which projects the user trusts, in the user's own folder.
#[derive(Clone, Debug)]
pub struct TrustStore {
    folder: PathBuf,
}

impl TrustStore {
    /// Keeps the records in Rizy's folder `home`, one file per project.
    #[must_use]
    pub fn new(home: &Path) -> Self {
        Self {
            folder: home.join("trust"),
        }
    }

    fn record(&self, project: &Project) -> PathBuf {
        let hash = ContentHash::of(project.folder.as_os_str().as_encoded_bytes());
        let hash = hash.to_string().replace(':', "-");
        self.folder.join(format!("{hash}.json"))
    }

    /// Records that the user looked at `project` and agrees to use it. Ask first: this is never
    /// the default.
    ///
    /// # Errors
    /// Returns [`TrustError::Changed`] if it is no longer what the user saw, or another error if
    /// the consent cannot be saved.
    pub fn trust(&self, project: &Project) -> Result<(), TrustError> {
        let files = project.hashes()?;
        if Project::inspect(&project.folder)? != *project {
            let folder = project.folder.display().to_string();
            return Err(TrustError::Changed(folder));
        }
        let consent = Consent {
            folder: project.folder.clone(),
            files,
        };
        let path = self.record(project);
        self.save(&path, &consent).map_err(failed(&path))
    }

    fn save(&self, path: &Path, consent: &Consent) -> io::Result<()> {
        fs::create_dir_all(&self.folder)?;
        let new = path.with_extension(format!("{}.tmp", std::process::id()));
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&new)?;
        file.write_all(&serde_json::to_vec_pretty(consent)?)?;
        file.sync_all()?;
        fs::rename(new, path)
    }

    /// Whether the user agreed to exactly what the project contains now. Any change to its files
    /// ends the consent.
    ///
    /// # Errors
    /// Returns [`TrustError`] if that cannot be found out.
    pub fn check(&self, project: &Project) -> Result<Option<Trusted>, TrustError> {
        let path = self.record(project);
        let text = match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(failed(&path))?,
        };
        let Ok(consent) = serde_json::from_slice::<Consent>(&text) else {
            return Ok(None);
        };
        let holds = consent.folder == project.folder && consent.files == project.hashes()?;
        Ok(holds.then(|| Trusted {
            project: project.clone(),
            files: consent.files,
            with_code: false,
        }))
    }

    /// Takes the consent back.
    ///
    /// # Errors
    /// Returns [`TrustError`] if the record cannot be deleted.
    pub fn forget(&self, project: &Project) -> Result<(), TrustError> {
        let path = self.record(project);
        match fs::remove_file(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other.map_err(failed(&path)),
        }
    }
}

/// A project that the user trusts. Its files are only read through this.
#[derive(Clone, Debug)]
pub struct Trusted {
    project: Project,
    files: BTreeMap<String, ContentHash>,
    with_code: bool,
}

impl Trusted {
    /// Allows its code as well. This is the second consent: call it only for an explicit flag, not
    /// for a setting that was saved.
    #[must_use]
    pub fn allowing_code(self) -> Self {
        Self {
            with_code: true,
            ..self
        }
    }

    /// Reads a file of the project, if there is one of this name.
    ///
    /// # Errors
    /// Returns [`TrustError`] if the consent does not cover the file, or it is not the one that the
    /// user agreed to.
    pub fn read(&self, name: &str) -> Result<Option<Vec<u8>>, TrustError> {
        let Some(hash) = self.files.get(name) else {
            return Ok(None);
        };
        if name == NEVER {
            return Err(TrustError::Never(name.into()));
        }
        if kind(name) == Kind::Code && !self.with_code {
            return Err(TrustError::NeedsFlag(name.into()));
        }
        let path = self.project.path(name);
        let content = fs::read(&path).map_err(failed(&path))?;
        let is_same = hash.verify(&content).is_ok();
        is_same
            .then_some(Some(content))
            .ok_or_else(|| TrustError::Changed(name.into()))
    }
}
