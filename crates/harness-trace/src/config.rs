use crate::Level;
use harness_store::DataClass;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// What is recorded, where, and for how long.
#[derive(Clone, Debug, PartialEq)]
pub struct TraceConfig {
    /// How much is recorded.
    pub level: Level,
    /// The folder that everything goes into.
    pub root: PathBuf,
    /// How long traces are kept, in days.
    pub retain_days: u32,
    /// How much they may take up in all, in gigabytes.
    pub retain_max_gb: f64,
    /// Fields whose values are never recorded.
    pub redact: Vec<String>,
    /// The most sensitive data an export may contain.
    pub export_class: DataClass,
}

/// Why the settings were rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The file is not valid.
    #[error("{0}")]
    Invalid(String),
    /// A project tried to change something that only the user may.
    #[error("only your own settings can set trace.{0}, not a project's")]
    NotForWorkspaces(String),
}

#[derive(Default, Deserialize)]
struct File {
    #[serde(default)]
    trace: Section,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Section {
    level: Option<Level>,
    root: Option<String>,
    retain_days: Option<u32>,
    retain_max_gb: Option<f64>,
    redact: Option<Vec<String>>,
    export_class: Option<DataClass>,
    /// The user's settings for single workspaces, by path.
    #[serde(default)]
    workspace: BTreeMap<PathBuf, Workspace>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    level: Level,
}

impl TraceConfig {
    /// Nothing is recorded. Traces would go to `.rizy/traces` in the folder `home`.
    #[must_use]
    pub fn off(home: &Path) -> Self {
        Self {
            level: Level::Off,
            root: home.join(".rizy/traces"),
            retain_days: 90,
            retain_max_gb: 20.0,
            redact: ["api_key", "authorization", "password", "token"]
                .map(Into::into)
                .into(),
            export_class: DataClass::Internal,
        }
    }

    /// Reads the user's settings and those of the project in the folder `workspace`. A project
    /// can only have less recorded, because it may come from a stranger.
    ///
    /// # Errors
    /// Returns [`ConfigError`] if a file is invalid or the project's goes too far.
    pub fn load(
        user: &str,
        project: &str,
        workspace: &Path,
        home: &Path,
    ) -> Result<Self, ConfigError> {
        let read = |text: &str| -> Result<Section, ConfigError> {
            let file = toml::from_str::<File>(text);
            file.map(|file| file.trace)
                .map_err(|error| ConfigError::Invalid(error.to_string()))
        };
        let (user, project) = (read(user)?, read(project)?);
        let off = Self::off(home);
        for (name, set) in [
            ("root", project.root.is_some()),
            ("retain_days", project.retain_days.is_some()),
            ("retain_max_gb", project.retain_max_gb.is_some()),
            ("redact", project.redact.is_some()),
            ("export_class", project.export_class.is_some()),
            ("workspace", !project.workspace.is_empty()),
        ] {
            if set {
                return Err(ConfigError::NotForWorkspaces(name.into()));
            }
        }
        let here = user.workspace.get(workspace).map(|settings| settings.level);
        let level = here.or(user.level).unwrap_or_default();
        let root = user.root.map(|root| match root.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => PathBuf::from(root),
        });
        let retain_max_gb = user.retain_max_gb.unwrap_or(off.retain_max_gb);
        if !retain_max_gb.is_finite() || retain_max_gb < 0.0 {
            return Err(ConfigError::Invalid(
                "retain_max_gb must not be negative".into(),
            ));
        }
        Ok(Self {
            level: project.level.map_or(level, |lower| level.min(lower)),
            root: root.unwrap_or(off.root),
            retain_days: user.retain_days.unwrap_or(off.retain_days),
            retain_max_gb,
            redact: user.redact.unwrap_or(off.redact),
            export_class: user.export_class.unwrap_or(off.export_class),
        })
    }
}
