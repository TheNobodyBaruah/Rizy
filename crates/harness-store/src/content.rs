use crate::{StoreError, error::io_error, session::create_folder};
use harness_types::ContentHash;
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// Files that are named by their content, so they never change and are never stored twice.
#[derive(Clone, Debug)]
pub struct ContentStore {
    root: PathBuf,
}

impl ContentStore {
    /// Uses the folder `root`, creating it if necessary.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if that is impossible.
    pub fn open(root: &Path) -> Result<Self, StoreError> {
        create_folder(root).map_err(|error| io_error(root, error))?;
        Ok(Self { root: root.into() })
    }

    /// Stores `content` and returns its address.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if it cannot be written.
    pub fn put(&self, content: &[u8]) -> Result<ContentHash, StoreError> {
        let hash = ContentHash::of(content);
        if self.file(hash).is_err() {
            let mut file = self.temporary()?;
            file.write_all(content)
                .map_err(|error| io_error(&self.root, error))?;
            self.keep(file, hash)?;
        }
        Ok(hash)
    }

    /// Stores a copy of the file at `path`, without holding it in memory.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if it cannot be copied.
    pub fn put_file(&self, path: &Path) -> Result<ContentHash, StoreError> {
        let mut source = File::open(path).map_err(|error| io_error(path, error))?;
        let mut copy = self.temporary()?;
        io::copy(&mut source, &mut copy).map_err(|error| io_error(path, error))?;
        // The copy is hashed, not the source, which can change meanwhile.
        let hash = hash(copy.path())?;
        if self.file(hash).is_err() {
            self.keep(copy, hash)?;
        }
        Ok(hash)
    }

    /// Stores what `source` gives, unless that is more than `most` bytes. Nothing is held in memory.
    ///
    /// # Errors
    /// Returns [`StoreError::TooLarge`], or [`StoreError::Io`] if it cannot be copied.
    pub fn put_from(&self, source: impl Read, most: u64) -> Result<ContentHash, StoreError> {
        let mut copy = self.temporary()?;
        let copied = io::copy(&mut source.take(most.saturating_add(1)), &mut copy);
        if copied.map_err(|error| io_error(&self.root, error))? > most {
            return Err(StoreError::TooLarge { most });
        }
        let hash = hash(copy.path())?;
        if self.file(hash).is_err() {
            self.keep(copy, hash)?;
        }
        Ok(hash)
    }

    /// Makes a copy at `path`, where nothing may be yet, for someone who must not see the store. The
    /// copy itself is checked, so nothing can change in between.
    ///
    /// # Errors
    /// As [`Self::get`]. There is no copy then.
    pub fn copy_to(&self, wanted: ContentHash, path: &Path) -> Result<(), StoreError> {
        let own = self.path(wanted);
        let mut source = File::open(&own).map_err(|error| missing(&own, wanted, error))?;
        let fail = |error| io_error(path, error);
        let mut copy = File::create_new(path).map_err(fail)?;
        let copied = io::copy(&mut source, &mut copy).map_err(fail);
        let actual = copied.and_then(|_| hash(path));
        if matches!(actual, Ok(actual) if actual == wanted) {
            return Ok(());
        }
        let _ = fs::remove_file(path);
        actual.and(Err(StoreError::Corrupt { path: own }))
    }

    /// Reads content back.
    ///
    /// # Errors
    /// Returns [`StoreError::Missing`] or [`StoreError::Corrupt`] if it is not there intact.
    pub fn get(&self, hash: ContentHash) -> Result<Vec<u8>, StoreError> {
        let path = self.path(hash);
        let content = fs::read(&path).map_err(|error| missing(&path, hash, error))?;
        if hash.verify(&content).is_err() {
            return Err(StoreError::Corrupt { path });
        }
        Ok(content)
    }

    /// Checks content and returns where it is, for programs that need a file. Never write to it.
    ///
    /// # Errors
    /// As [`Self::get`].
    pub fn file(&self, hash: ContentHash) -> Result<PathBuf, StoreError> {
        let path = self.path(hash);
        let file = File::open(&path).map_err(|error| missing(&path, hash, error))?;
        let actual = ContentHash::of_reader(file).map_err(|error| io_error(&path, error))?;
        if actual != hash {
            return Err(StoreError::Corrupt { path });
        }
        Ok(path)
    }

    /// Whether the content is there. Only reading it tells whether it is intact.
    #[must_use]
    pub fn contains(&self, hash: ContentHash) -> bool {
        self.path(hash).is_file()
    }

    /// Everything in the store, with its size in bytes.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if a folder cannot be read.
    pub fn list(&self) -> Result<Vec<(ContentHash, u64)>, StoreError> {
        let read = |folder: &Path| -> Result<Vec<fs::DirEntry>, StoreError> {
            let entries = fs::read_dir(folder).and_then(Iterator::collect);
            entries.map_err(|error| io_error(folder, error))
        };
        let mut found = Vec::new();
        for folder in read(&self.root)?
            .into_iter()
            .filter(|entry| entry.path().is_dir())
        {
            for file in read(&folder.path())? {
                let (start, end) = (folder.file_name(), file.file_name());
                let name = format!(
                    "blake3:{}{}",
                    start.to_string_lossy(),
                    end.to_string_lossy()
                );
                if let Ok(hash) = name.parse() {
                    let size = file
                        .metadata()
                        .map_err(|error| io_error(&file.path(), error))?;
                    found.push((hash, size.len()));
                }
            }
        }
        Ok(found)
    }

    /// Deletes content. Only do this when nothing refers to it any more.
    ///
    /// # Errors
    /// Returns [`StoreError`] if it is not there or cannot be deleted.
    pub fn remove(&self, hash: ContentHash) -> Result<(), StoreError> {
        let path = self.path(hash);
        fs::remove_file(&path).map_err(|error| missing(&path, hash, error))
    }

    pub(crate) fn temporary(&self) -> Result<NamedTempFile, StoreError> {
        NamedTempFile::new_in(&self.root).map_err(|error| io_error(&self.root, error))
    }

    /// Two levels, because folders with very many files are slow.
    fn path(&self, hash: ContentHash) -> PathBuf {
        let name = hash.to_string().replace("blake3:", "");
        self.root.join(&name[..2]).join(&name[2..])
    }

    /// Moves a finished file into place in one step, so nobody sees half of it.
    fn keep(&self, file: NamedTempFile, hash: ContentHash) -> Result<(), StoreError> {
        let path = self.path(hash);
        let folder = path.parent().unwrap_or(&self.root);
        create_folder(folder).map_err(|error| io_error(folder, error))?;
        place(file, &path)
    }
}

/// Moves a finished file to `path` in one step and makes sure that it stays there.
pub fn place(file: NamedTempFile, path: &Path) -> Result<(), StoreError> {
    let fail = |error| io_error(path, error);
    file.as_file().sync_all().map_err(fail)?;
    let mut permissions = file.as_file().metadata().map_err(fail)?.permissions();
    permissions.set_readonly(true);
    file.as_file().set_permissions(permissions).map_err(fail)?;
    file.persist(path).map_err(|error| fail(error.error))?;
    #[cfg(unix)]
    if let Some(folder) = path.parent() {
        File::open(folder)
            .and_then(|folder| folder.sync_all())
            .map_err(fail)?;
    }
    Ok(())
}

fn hash(path: &Path) -> Result<ContentHash, StoreError> {
    let hash = File::open(path).and_then(ContentHash::of_reader);
    hash.map_err(|error| io_error(path, error))
}

fn missing(path: &Path, hash: ContentHash, error: io::Error) -> StoreError {
    if error.kind() == io::ErrorKind::NotFound {
        StoreError::Missing(hash)
    } else {
        io_error(path, error)
    }
}
