//! Types every other crate shares: content hashes, time-ordered identifiers, typed errors and
//! the secret scrubber.

mod error;
mod hash;
mod id;
pub mod secrets;

pub use error::Error;
pub use hash::ContentHash;
pub use id::Id;
