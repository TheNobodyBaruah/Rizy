use crate::Endpoint;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, str::FromStr};

/// Something a model can do. Routing asks for these, never for a product name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Calls tools.
    Tools,
    /// Accepts images.
    Vision,
    /// Follows an output schema.
    StructuredOutput,
    /// Produces reasoning content.
    Reasoning,
    /// Its reasoning carries a signature that must be kept verbatim.
    ReasoningOpaque,
    /// Caches prompt prefixes.
    PromptCaching,
}

/// A model's name, written `vendor/name`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub struct ModelId(String);

impl ModelId {
    /// The part before the first slash: the name of the configured provider.
    #[must_use]
    pub fn vendor(&self) -> &str {
        self.0.split_once('/').map_or("", |(vendor, _)| vendor)
    }

    /// The rest, as the provider spells it.
    #[must_use]
    pub fn name(&self) -> &str {
        self.0.split_once('/').map_or("", |(_, name)| name)
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<ModelId> for String {
    fn from(id: ModelId) -> Self {
        id.0
    }
}

impl TryFrom<String> for ModelId {
    type Error = CatalogueError;

    fn try_from(text: String) -> Result<Self, CatalogueError> {
        text.parse()
    }
}

impl FromStr for ModelId {
    type Err = CatalogueError;

    fn from_str(text: &str) -> Result<Self, CatalogueError> {
        let valid = text
            .split_once('/')
            .is_some_and(|(vendor, name)| !vendor.is_empty() && !name.is_empty())
            && !text.contains(char::is_whitespace);
        if valid {
            Ok(Self(text.into()))
        } else {
            Err(CatalogueError::InvalidId(text.into()))
        }
    }
}

/// What one model supports and costs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelDescriptor {
    /// The model.
    pub id: ModelId,
    /// What it can do.
    pub capabilities: BTreeSet<Capability>,
    /// Context window in tokens.
    pub context_window: u32,
    /// US dollars per million input tokens.
    pub usd_per_mtok_in: f64,
    /// US dollars per million output tokens.
    pub usd_per_mtok_out: f64,
}

impl ModelDescriptor {
    fn problem(&self) -> Option<&'static str> {
        let price = |usd: f64| usd.is_finite() && usd >= 0.0;
        let has = |capability| self.capabilities.contains(&capability);
        if self.context_window == 0 {
            Some("context_window must be greater than zero")
        } else if !price(self.usd_per_mtok_in) || !price(self.usd_per_mtok_out) {
            Some("prices must be zero or more")
        } else if has(Capability::ReasoningOpaque) && !has(Capability::Reasoning) {
            Some("reasoning_opaque needs reasoning")
        } else {
            None
        }
    }
}

/// Why a list of models was rejected.
#[derive(Debug, thiserror::Error)]
pub enum CatalogueError {
    /// Not valid TOML, or an unknown field or capability. The message gives the line.
    #[error("{0}")]
    Format(#[from] toml::de::Error),
    /// The name is not `vendor/name`.
    #[error("invalid model name {0:?}: expected \"vendor/name\"")]
    InvalidId(String),
    /// Two providers have the same name.
    #[error("provider {0:?} is listed twice")]
    DuplicateProvider(String),
    /// A descriptor contradicts itself.
    #[error("model {id}: {problem}")]
    Invalid {
        /// The model.
        id: ModelId,
        /// What is wrong with it.
        problem: &'static str,
    },
}

/// The configured models.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Catalogue {
    /// Where to reach each provider. A model belongs to the provider its name starts with.
    pub providers: Vec<Endpoint>,
    /// Descriptors in the order they were written.
    pub models: Vec<ModelDescriptor>,
}

impl Catalogue {
    /// Reads `[[provider]]` and `[[model]]` tables.
    ///
    /// # Errors
    /// Returns [`CatalogueError`] for unknown fields or capabilities and impossible values.
    pub fn from_toml(text: &str) -> Result<Self, CatalogueError> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct File {
            #[serde(default)]
            provider: Vec<Endpoint>,
            #[serde(default)]
            model: Vec<ModelDescriptor>,
        }
        let File {
            provider: providers,
            model: models,
        } = toml::from_str(text)?;
        let mut names = BTreeSet::new();
        if let Some(repeated) = providers.iter().find(|p| !names.insert(&p.name)) {
            return Err(CatalogueError::DuplicateProvider(repeated.name.clone()));
        }
        let mut seen = BTreeSet::new();
        for model in &models {
            let duplicate = (!seen.insert(&model.id)).then_some("listed twice");
            if let Some(problem) = duplicate.or_else(|| model.problem()) {
                return Err(CatalogueError::Invalid {
                    id: model.id.clone(),
                    problem,
                });
            }
        }
        Ok(Self { providers, models })
    }
}
