use harness_ai::{Capability, ModelDescriptor, ModelId};
use serde::{Deserialize, Serialize, de::IntoDeserializer};
use std::{fmt, str::FromStr};

/// A pin or requirement that cannot be read.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct InvalidPin(String);

/// Something a model must offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Need {
    /// A capability, written by name, such as `vision`.
    Capability(Capability),
    /// A context window of at least this many tokens, written `context>=200k` or `200k`.
    Context(u32),
}

impl Need {
    pub(crate) fn is_met_by(self, model: &ModelDescriptor) -> bool {
        match self {
            Self::Capability(capability) => model.capabilities.contains(&capability),
            Self::Context(tokens) => model.context_window >= tokens,
        }
    }
}

impl FromStr for Need {
    type Err = InvalidPin;

    fn from_str(text: &str) -> Result<Self, InvalidPin> {
        let error = || {
            InvalidPin(format!(
                "unknown requirement {text:?}: expected a capability such as \"vision\", or \"context>=200k\""
            ))
        };
        let text = text.trim();
        let size = text.strip_prefix("context>=").unwrap_or(text);
        if size.starts_with(|c: char| c.is_ascii_digit()) {
            let (digits, unit) = match size.as_bytes().last() {
                Some(b'k') => (&size[..size.len() - 1], 1_000),
                Some(b'm') => (&size[..size.len() - 1], 1_000_000),
                _ => (size, 1),
            };
            let tokens = digits.parse::<u32>().ok().and_then(|n| n.checked_mul(unit));
            return tokens.map(Self::Context).ok_or_else(error);
        }
        let name: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            text.into_deserializer();
        Capability::deserialize(name)
            .map(Self::Capability)
            .map_err(|_| error())
    }
}

impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capability(capability) => capability.serialize(f),
            Self::Context(n) if n % 1000 == 0 => write!(f, "context>={}k", n / 1000),
            Self::Context(n) => write!(f, "context>={n}"),
        }
    }
}

/// How a scope names its model (FR-3.4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(into = "String", try_from = "String")]
pub enum Pin {
    /// `vendor/name`: this model or none.
    Exact(ModelId),
    /// `vendor/*`: the best of one vendor. `local/*` is any model on a local endpoint.
    Family(String),
    /// `caps:[vision,200k]`: the cheapest model that offers these. `caps:cheapest` asks for
    /// nothing beyond what the stage needs.
    Capabilities(Vec<Need>),
    /// `max_cost_per_mtok:3.00`: automatic choice among models that cost no more than this, in
    /// US dollars per million tokens, for input and for output.
    Ceiling(f64),
}

impl FromStr for Pin {
    type Err = InvalidPin;

    fn from_str(text: &str) -> Result<Self, InvalidPin> {
        if text == "caps:cheapest" {
            return Ok(Self::Capabilities(Vec::new()));
        }
        if let Some(list) = text.strip_prefix("caps:") {
            let list = list
                .strip_prefix('[')
                .and_then(|list| list.strip_suffix(']'));
            let list = list.ok_or_else(|| {
                InvalidPin(format!(
                    "invalid pin {text:?}: expected caps:[...] or caps:cheapest"
                ))
            })?;
            return list
                .split(',')
                .map(str::parse)
                .collect::<Result<_, _>>()
                .map(Self::Capabilities);
        }
        if let Some(price) = text.strip_prefix("max_cost_per_mtok:") {
            let price = price
                .parse()
                .ok()
                .filter(|usd: &f64| usd.is_finite() && *usd >= 0.0);
            return price.map(Self::Ceiling).ok_or_else(|| {
                InvalidPin(format!(
                    "invalid pin {text:?}: expected a price such as 3.00"
                ))
            });
        }
        let id: ModelId = text.parse().map_err(|_| {
            InvalidPin(format!(
                "invalid pin {text:?}: expected vendor/name, vendor/*, caps:[...] or max_cost_per_mtok:N"
            ))
        })?;
        Ok(if id.name() == "*" {
            Self::Family(id.vendor().into())
        } else {
            Self::Exact(id)
        })
    }
}

impl fmt::Display for Pin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(id) => id.fmt(f),
            Self::Family(vendor) => write!(f, "{vendor}/*"),
            Self::Capabilities(needs) if needs.is_empty() => f.write_str("caps:cheapest"),
            Self::Capabilities(needs) => {
                let needs: Vec<_> = needs.iter().map(ToString::to_string).collect();
                write!(f, "caps:[{}]", needs.join(","))
            }
            Self::Ceiling(usd) => write!(f, "max_cost_per_mtok:{usd}"),
        }
    }
}

macro_rules! as_text {
    ($type:ty) => {
        impl From<$type> for String {
            fn from(value: $type) -> Self {
                value.to_string()
            }
        }

        impl TryFrom<String> for $type {
            type Error = InvalidPin;

            fn try_from(text: String) -> Result<Self, InvalidPin> {
                text.parse()
            }
        }
    };
}
as_text!(Need);
as_text!(Pin);
