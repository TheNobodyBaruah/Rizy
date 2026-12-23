//! Credentials that the user lets sandboxed programs see. By default there are none.

use harness_types::secrets::REDACTED;
use serde::Deserialize;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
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
struct Section {
    credentials: Option<bool>,
    credential_files: Option<Vec<String>>,
    credential_variables: Option<Vec<String>>,
}

impl Credentials {
    /// Reads the section `[sandbox]` of the user's settings. The project's settings are read only
    /// to reject any that try the same.
    ///
    /// # Errors
    /// Returns [`CredentialsError`] if the settings are invalid or a project goes too far.
    pub fn load(user: &str, project: &str) -> Result<Self, CredentialsError> {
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
        ] {
            if is_set {
                return Err(CredentialsError::NotForProjects(name));
            }
        }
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

    /// Options that make everything visible in a sandbox whose home folder is `inside`. Files
    /// cannot be changed there.
    pub(crate) fn options(&self, home: &Path, inside: &Path) -> Result<Vec<OsString>, String> {
        let mut options = Vec::<OsString>::new();
        let mut add = |parts: &[&OsStr]| options.extend(parts.iter().map(OsString::from));
        for file in &self.files {
            let turned_on = format!("{} is turned on in your settings, but", shown(file));
            let source = home.join(file).canonicalize();
            let source = source.map_err(|error| format!("{turned_on} cannot be read: {error}"))?;
            let own = home.canonicalize().map(|home| home.join(".rizy"));
            if own.is_ok_and(|own| source.starts_with(&own) || own.starts_with(&source)) {
                return Err(format!("{turned_on} it leads to Rizy's own settings"));
            }
            let place = inside.join(file);
            add(&["--ro-bind".as_ref(), source.as_ref(), place.as_ref()]);
            for socket in sockets(&source) {
                let place = place.join(socket);
                add(&["--ro-bind".as_ref(), "/dev/null".as_ref(), place.as_ref()]);
            }
        }
        for name in &self.variables {
            let missing = || format!("{name} is turned on in your settings, but is not set");
            let value = env::var_os(name).ok_or_else(missing)?;
            add(&["--setenv".as_ref(), name.as_ref(), &value]);
        }
        Ok(options)
    }

    /// Removes the values of the variables from what a program printed. This prevents accidents;
    /// a program that wants to can print them in another form.
    pub(crate) fn redact(&self, text: &mut Vec<u8>) {
        for name in &self.variables {
            let value = env::var_os(name).unwrap_or_default();
            let value = value.as_encoded_bytes();
            if value.len() < SHORTEST {
                continue;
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
    }
}

fn shown(file: &Path) -> String {
    format!("~/{}", file.display())
}

fn is_credential(name: &str) -> bool {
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

/// Sockets inside a folder, relative to it. They lead to programs outside the sandbox.
fn sockets(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let name = PathBuf::from(entry.file_name());
        if kind.is_dir() {
            let inner = sockets(&entry.path());
            found.extend(inner.iter().map(|socket| name.join(socket)));
        } else if !kind.is_file() && !kind.is_symlink() {
            found.push(name);
        }
    }
    found
}
