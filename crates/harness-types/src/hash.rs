use crate::Error;
use std::{fmt, str::FromStr};

/// The BLAKE3 hash that names a piece of content, written `blake3:<hex>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    /// Hashes `content`.
    #[must_use]
    pub fn of(content: &[u8]) -> Self {
        Self(*blake3::hash(content).as_bytes())
    }
    /// Hashes everything `reader` has, without holding it in memory.
    ///
    /// # Errors
    /// Returns the reader's error.
    pub fn of_reader(reader: impl std::io::Read) -> std::io::Result<Self> {
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(reader)?;
        Ok(Self(*hasher.finalize().as_bytes()))
    }
    /// Checks that `content` is what this hash names.
    ///
    /// # Errors
    /// Returns [`Error::HashMismatch`] if it is not.
    pub fn verify(&self, content: &[u8]) -> Result<(), Error> {
        let actual = Self::of(content);
        if actual == *self {
            Ok(())
        } else {
            Err(Error::HashMismatch {
                expected: *self,
                actual,
            })
        }
    }
}
impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "blake3:{}", blake3::Hash::from_bytes(self.0).to_hex())
    }
}
impl FromStr for ContentHash {
    type Err = Error;
    fn from_str(text: &str) -> Result<Self, Error> {
        text.strip_prefix("blake3:")
            .and_then(|hex| blake3::Hash::from_hex(hex).ok())
            .map(|hash| Self(*hash.as_bytes()))
            .filter(|hash| hash.to_string() == text) // one spelling per hash
            .ok_or_else(|| Error::InvalidHash(text.into()))
    }
}

impl From<ContentHash> for String {
    fn from(value: ContentHash) -> Self {
        value.to_string()
    }
}

impl TryFrom<String> for ContentHash {
    type Error = Error;

    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}
