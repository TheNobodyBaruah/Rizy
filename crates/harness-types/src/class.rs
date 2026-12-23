use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};

/// How sensitive the data in a session is, from least to most.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DataClass {
    /// Already published.
    Public,
    /// Not secret, but not published.
    Internal,
    /// Owned by the user's employer or a partner.
    Proprietary,
}

impl DataClass {
    /// Every class, least sensitive first.
    pub const ALL: [Self; 3] = [Self::Public, Self::Internal, Self::Proprietary];
}

impl fmt::Display for DataClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.serialize(f)
    }
}

impl FromStr for DataClass {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let known = Self::ALL
            .into_iter()
            .find(|class| class.to_string() == text);
        known.ok_or_else(|| "expected public, internal or proprietary".into())
    }
}
