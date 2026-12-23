//! Credentials that the user lets sandboxed programs see. By default there are none.

use harness_types::secrets::REDACTED;
use serde::Deserialize;
use std::{
    env,
    ffi::OsString,
    path::{Component, Path, PathBuf},
};

/// Shorter values are not removed from output, because they would match by chance.
const SHORTEST: usize = 8;

/// Variables that decide how programs work. They are not credentials.
const NOT_CREDENTIALS: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "IFS", "ENV", "BASH_ENV"];

/// Which real credentials programs may see. The default is none.
///
/// Programs can do with them what they like, so this is a decision for the user alone.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    /// Relative to the home folder.
    files: Vec<PathBuf>,
    variables: Vec<String>,
}

/// Why the settings were rejected.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CredentialsError {
    /// The settings are not valid.
    #[error("{0}")]
    Invalid(String),
    /// A project tried to change something that only the user may.
    #[error("only your own settings can set sandbox.{0}, not a project's")]
    NotForProjects(&'static str),
}

#[derive(Default, Deserialize)]
struct File {
    #[serde(default)]
    sandbox: Section,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Section {
    pub(crate) credentials: Option<bool>,
    credential_files: Option<Vec<String>>,
    pub(crate) credential_variables: Option<Vec<String>>,
    pub(crate) network: Option<NetworkSection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NetworkSection {
    pub hosts: Vec<String>,
    #[serde(default)]
    pub secret: Vec<SecretSection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SecretSection {
    pub variable: String,
    pub hosts: Vec<String>,
}

/// Reads the user's section, and rejects a project's settings that try the same.
pub(crate) fn sections(user: &str, project: &str) -> Result<Section, CredentialsError> {
    let read = |text: &str| {
        let file = toml::from_str::<File>(text);
        file.map(|file| file.sandbox)
            .map_err(|error| CredentialsError::Invalid(error.to_string()))
    };
    let (user, project) = (read(user)?, read(project)?);
    for (name, is_set) in [
        ("credentials", project.credentials.is_some()),
        ("credential_files", project.credential_files.is_some()),
        (
            "credential_variables",
            project.credential_variables.is_some(),
        ),
        ("network", project.network.is_some()),
    ] {
        if is_set {
            return Err(CredentialsError::NotForProjects(name));
        }
    }
    Ok(user)
}

impl Credentials {
    /// Reads the section `[sandbox]` of the user's settings. The project's settings are read only
    /// to reject any that try the same.
    ///
    /// # Errors
    /// Returns [`CredentialsError`] if the settings are invalid or a project goes too far.
    pub fn load(user: &str, project: &str) -> Result<Self, CredentialsError> {
        let user = sections(user, project)?;
        if user.credentials != Some(true) {
            return Ok(Self::default());
        }
        let files = user.credential_files.unwrap_or_default();
        let files = files.iter().map(|file| below_home(file));
        let files = files.collect::<Result<Vec<_>, _>>()?;
        let variables = user.credential_variables.unwrap_or_default();
        if let Some(name) = variables.iter().find(|name| !is_credential(name)) {
            let reason = format!("credential_variables: {name:?} cannot be a credential");
            return Err(CredentialsError::Invalid(reason));
        }
        if files.is_empty() && variables.is_empty() {
            return Err(CredentialsError::Invalid(
                "credentials are turned on, but neither credential_files nor credential_variables \
                 says which"
                    .into(),
            ));
        }
        Ok(Self { files, variables })
    }

    /// What is turned on, without any values.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        let files = self.files.iter().map(|file| shown(file));
        files.chain(self.variables.iter().cloned()).collect()
    }

    /// Each file below the home folder, and its name for messages.
    pub(crate) fn files(&self) -> impl Iterator<Item = (&Path, String)> {
        self.files.iter().map(|file| (file.as_path(), shown(file)))
    }

    /// Each variable with its value.
    pub(crate) fn variables(&self) -> Result<Vec<(&str, OsString)>, String> {
        let mut found = Vec::new();
        for name in &self.variables {
            let missing = || format!("{name} is turned on in your settings, but is not set");
            found.push((name.as_str(), env::var_os(name).ok_or_else(missing)?));
        }
        Ok(found)
    }

    /// Removes the values of the variables from what a program printed. This prevents accidents;
    /// a program that wants to can print them in another form.
    pub(crate) fn redact(&self, text: &mut Vec<u8>) {
        for name in &self.variables {
            let value = env::var_os(name).unwrap_or_default();
            remove(text, value.as_encoded_bytes());
        }
    }
}

/// Removes every occurrence of `value` from `text`.
pub(crate) fn remove(text: &mut Vec<u8>, value: &[u8]) {
    if value.len() < SHORTEST {
        return;
    }
    let mut from = 0;
    while let Some(at) = text[from..]
        .windows(value.len())
        .position(|part| part == value)
    {
        let at = from + at;
        text.splice(at..at + value.len(), REDACTED.bytes());
        from = at + REDACTED.len();
    }
}

fn shown(file: &Path) -> String {
    format!("~/{}", file.display())
}

pub(crate) fn is_credential(name: &str) -> bool {
    let is_name = |c: char| c.is_ascii_alphanumeric() || c == '_';
    !name.is_empty()
        && name.chars().all(is_name)
        && !name.starts_with("LD_")
        && !NOT_CREDENTIALS.contains(&name)
}

fn below_home(file: &str) -> Result<PathBuf, CredentialsError> {
    let invalid = |reason| {
        let reason = format!("credential_files: {file:?} {reason}");
        CredentialsError::Invalid(reason)
    };
    let path = file.strip_prefix("~/").map(Path::new);
    let path = path.ok_or_else(|| invalid("must begin with \"~/\""))?;
    let is_plain = |part: Component<'_>| matches!(part, Component::Normal(_));
    if path.as_os_str().is_empty() || !path.components().all(is_plain) {
        return Err(invalid("must name something inside your home folder"));
    }
    if path.starts_with(".rizy") {
        return Err(invalid("holds Rizy's own settings"));
    }
    Ok(path.into())
}
