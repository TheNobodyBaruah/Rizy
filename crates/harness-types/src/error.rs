use crate::ContentHash;

/// Errors raised by the shared types.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The text is not `blake3:` followed by 64 lowercase hex digits.
    #[error("invalid content hash {0:?}: expected \"blake3:\" and 64 lowercase hex digits")]
    InvalidHash(String),
    /// The text is not a canonical 26-character identifier.
    #[error("invalid identifier {0:?}: expected 26 uppercase Crockford base32 characters")]
    InvalidId(String),
    /// Content does not match the hash it was addressed by.
    #[error("content hash mismatch: expected {expected}, found {actual}")]
    HashMismatch {
        /// The hash the content was requested by.
        expected: ContentHash,
        /// The hash of the content that was found.
        actual: ContentHash,
    },
}
