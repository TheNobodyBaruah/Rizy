use crate::Error;
use std::{
    fmt,
    str::FromStr,
    sync::{Mutex, PoisonError},
    thread,
    time::Duration,
};

static GENERATOR: Mutex<ulid::Generator> = Mutex::new(ulid::Generator::new());

/// A unique identifier that sorts by creation time (a ULID).
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(into = "String", try_from = "String")]
pub struct Id(ulid::Ulid);

impl Id {
    /// Creates an identifier greater than every one this process created before.
    #[must_use]
    pub fn generate() -> Self {
        loop {
            let mut generator = GENERATOR.lock().unwrap_or_else(PoisonError::into_inner);
            if let Ok(id) = generator.generate() {
                return Self(id);
            }
            drop(generator);
            // This millisecond's identifiers ran out; the next one has more.
            thread::sleep(Duration::from_millis(1));
        }
    }
}
impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl FromStr for Id {
    type Err = Error;
    fn from_str(text: &str) -> Result<Self, Error> {
        ulid::Ulid::from_string(text)
            .map(Self)
            .ok()
            .filter(|id| id.to_string() == text) // one spelling per identifier
            .ok_or_else(|| Error::InvalidId(text.into()))
    }
}

impl From<Id> for String {
    fn from(value: Id) -> Self {
        value.to_string()
    }
}

impl TryFrom<String> for Id {
    type Error = Error;

    fn try_from(text: String) -> Result<Self, Error> {
        text.parse()
    }
}
