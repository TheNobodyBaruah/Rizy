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

    /// Whether a session of the class `own` may learn about data of the class `data`. What nobody has
    /// classified could be anything, so only a session like that itself may, or one that may
    /// see everything.
    pub fn may_see(own: Option<Self>, data: Option<Self>) -> bool {
        match data {
            Some(data) => data <= own.unwrap_or(Self::Public),
            None => matches!(own, None | Some(Self::Proprietary)),
        }
    }

    /// The class of something made from several parts: that of the most sensitive one. `None` means
    /// that nobody knows, and then nobody knows the whole either, unless it can get no worse.
    pub fn of_all(parts: impl IntoIterator<Item = Option<Self>>) -> Option<Self> {
        let (mut most, mut is_known) = (None, true);
        for part in parts {
            is_known &= part.is_some();
            most = most.max(part);
        }
        most.filter(|most| is_known || *most == Self::Proprietary)
    }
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
