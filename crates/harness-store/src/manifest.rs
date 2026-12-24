use crate::{ContentStore, StoreError, content::place, error::io_error, session::create_folder};
use harness_types::{ContentHash, DataClass, Id};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

/// Where an artefact came from. A record is identified by its own hash, so the same content can
/// have several origins.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The artefact.
    pub content: ContentHash,
    /// The records of what it was made from.
    pub parents: Vec<ContentHash>,
    /// How sensitive it is, with all that it was made from. `None` if nobody knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_class: Option<DataClass>,
    /// How it came about.
    pub origin: Origin,
}

/// How an artefact came about.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Origin {
    /// It is a raw input.
    Source {
        /// Where it is from, such as an address or who supplied it.
        from: String,
    },
    /// A tool made it.
    Tool {
        /// The tool.
        tool: String,
        /// The tool's version.
        version: String,
        /// Every setting that affects the result.
        settings: Value,
        /// The model that asked for it.
        model: String,
        /// The step in which it asked, as in the trace.
        step: Id,
        /// What it is for.
        why: String,
    },
}

/// Records of artefacts, one small file each. Files are never changed, and their names follow
/// from their content, so merging two branches in git simply keeps both sides' files.
#[derive(Clone, Debug)]
pub struct Manifest {
    root: PathBuf,
}

impl Manifest {
    /// Uses the folder `root`, creating it if necessary.
    ///
    /// # Errors
    /// Returns [`StoreError::Io`] if that is impossible.
    pub fn open(root: &Path) -> Result<Self, StoreError> {
        create_folder(root).map_err(|error| io_error(root, error))?;
        Ok(Self { root: root.into() })
    }

    /// Records an artefact whose content is in `store`, and returns the record's identifier.
    ///
    /// # Errors
    /// Returns [`StoreError::Missing`] if the content is not stored, and
    /// [`StoreError::UnknownParent`] if a parent has no record here.
    pub fn add(&self, record: &Record, store: &ContentStore) -> Result<ContentHash, StoreError> {
        if !store.contains(record.content) {
            return Err(StoreError::Missing(record.content));
        }
        for parent in &record.parents {
            self.get(*parent)?;
        }
        // Without a line break, so that git has no line ending to convert.
        let text = serde_json::to_vec(record)?;
        let id = ContentHash::of(&text);
        let path = self.path(id);
        if self.get(id).is_err() {
            let fail = |error| io_error(&path, error);
            let mut file = NamedTempFile::new_in(&self.root).map_err(fail)?;
            file.write_all(&text).map_err(fail)?;
            place(file, &path)?;
        }
        Ok(id)
    }

    /// Reads a record.
    ///
    /// # Errors
    /// Returns [`StoreError::UnknownParent`] if there is none, and [`StoreError::Corrupt`] if it
    /// was changed.
    pub fn get(&self, id: ContentHash) -> Result<Record, StoreError> {
        let path = self.path(id);
        let text = fs::read(&path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => StoreError::UnknownParent(id),
            _ => io_error(&path, error),
        })?;
        if id.verify(&text).is_err() {
            return Err(StoreError::Corrupt { path });
        }
        Ok(serde_json::from_slice(&text)?)
    }

    /// The record and everything it goes back to, nearest first.
    ///
    /// # Errors
    /// As [`Self::get`], for any of them.
    pub fn lineage(&self, id: ContentHash) -> Result<Vec<(ContentHash, Record)>, StoreError> {
        let (mut found, mut known) = (vec![(id, self.get(id)?)], HashSet::from([id]));
        let mut next = 0;
        while next < found.len() {
            for parent in found[next].1.parents.clone() {
                if known.insert(parent) {
                    found.push((parent, self.get(parent)?));
                }
            }
            next += 1;
        }
        Ok(found)
    }

    fn path(&self, id: ContentHash) -> PathBuf {
        let name = id.to_string().replace("blake3:", "");
        self.root.join(name).with_extension("json")
    }
}
