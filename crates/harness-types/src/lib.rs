//! Types every other crate shares: content hashes, time-ordered identifiers, typed errors and
//! the secret scrubber.

mod class;
mod error;
mod hash;
mod id;
pub mod secrets;

pub use class::DataClass;
pub use error::Error;
pub use hash::ContentHash;
pub use id::Id;
