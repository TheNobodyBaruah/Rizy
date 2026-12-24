//! What sandboxed programs may reach on the internet. By default that is nothing (FR-6.6).

use crate::{
    BoxFuture, CredentialsError,
    credentials::{Section, is_credential, sections},
};
use std::{
    collections::BTreeSet,
    fmt, io,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};
use tokio::net::{TcpStream, lookup_host};

/// The hosts that sandboxed programs may reach, and the keys they may use there without seeing
/// them. The default is none.
#[derive(Clone)]
pub struct Network {
    pub(crate) hosts: BTreeSet<String>,
    pub(crate) secrets: Vec<Secret>,
    pub(crate) helper: Option<PathBuf>,
    pub(crate) outside: Arc<dyn Outside>,
}

/// An environment variable whose value only the gate uses.
#[derive(Clone, Debug)]
pub(crate) struct Secret {
    pub variable: String,
    pub hosts: BTreeSet<String>,
}

/// How the gate reaches the internet. It decides itself which addresses are allowed.
pub trait Outside: Send + Sync {
    /// The addresses of a host.
    fn look_up<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>>;

    /// Connects to exactly this address.
    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>>;

    /// Certificates, in the DER format, of the authorities that vouch for hosts.
    fn authorities(&self) -> Vec<Vec<u8>>;
}

impl Default for Network {
    fn default() -> Self {
        Self {
            hosts: BTreeSet::new(),
            secrets: Vec::new(),
            helper: None,
            outside: Arc::new(Internet::default()),
        }
    }
}

impl fmt::Debug for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Network")
            .field("hosts", &self.hosts)
            .field("secrets", &self.secrets)
            .finish_non_exhaustive()
    }
}

impl Network {
    /// Reads the section `[sandbox.network]` of the user's settings. The project's settings are
    /// read only to reject any that try the same.
    ///
    /// # Errors
    /// Returns [`CredentialsError`] if the settings are invalid or a project goes too far.
    pub fn load(user: &str, project: &str) -> Result<Self, CredentialsError> {
        let Section {
            network,
            credentials,
            credential_variables,
            ..
        } = sections(user, project)?;
        let Some(network) = network else {
            return Ok(Self::default());
        };
        // The list has no effect while the switch is off.
        let is_on = credentials == Some(true);
        let invalid = |reason: String| CredentialsError::Invalid(format!("network: {reason}"));
        let all = |hosts: Vec<String>| -> Result<BTreeSet<String>, CredentialsError> {
            match hosts.iter().find(|host| !is_host(host)) {
                Some(host) => Err(invalid(format!(
                    "{host:?} is not the full name of a host, such as \"api.github.com\""
                ))),
                None => Ok(hosts.into_iter().collect()),
            }
        };
        let hosts = all(network.hosts)?;
        let mut secrets = Vec::<Secret>::new();
        for secret in network.secret {
            let (variable, own) = (secret.variable, all(secret.hosts)?);
            let is_shown = is_on
                && credential_variables
                    .iter()
                    .flatten()
                    .any(|v| *v == variable);
            let problem = if !is_credential(&variable) {
                "cannot be a credential"
            } else if is_shown {
                "is in credential_variables too, which would show the real value"
            } else if secrets.iter().any(|known| known.variable == variable) {
                "is listed twice"
            } else if own.is_empty() {
                "needs the hosts it is meant for"
            } else if !own.is_subset(&hosts) {
                "is meant for a host that is not in network.hosts"
            } else {
                secrets.push(Secret {
                    variable,
                    hosts: own,
                });
                continue;
            };
            return Err(invalid(format!("{variable:?} {problem}")));
        }
        Ok(Self {
            hosts,
            secrets,
            ..Self::default()
        })
    }

    /// Names the program that opens the way inside the sandbox. It has to do nothing but call
    /// [`crate::open_way_out`].
    #[must_use]
    pub fn with_helper(self, helper: &Path) -> Self {
        Self {
            helper: Some(helper.into()),
            ..self
        }
    }

    /// Reaches the internet in another way, for tests. No setting does this.
    #[must_use]
    pub fn with_outside(self, outside: Arc<dyn Outside>) -> Self {
        Self { outside, ..self }
    }

    /// The same, but with no other hosts than these and no other keys than theirs.
    pub(crate) fn only(&self, hosts: &[String]) -> Result<Self, String> {
        if let Some(host) = hosts.iter().find(|host| !self.hosts.contains(*host)) {
            return Err(format!(
                "it needs {host:?}, which is not in sandbox.network.hosts of the user's settings"
            ));
        }
        let hosts: BTreeSet<String> = hosts.iter().cloned().collect();
        let mut secrets = self.secrets.clone();
        for secret in &mut secrets {
            secret.hosts.retain(|host| hosts.contains(host));
        }
        secrets.retain(|secret| !secret.hosts.is_empty());
        Ok(Self {
            hosts,
            secrets,
            ..self.clone()
        })
    }

    /// Whether anything can be reached at all.
    #[must_use]
    pub fn is_open(&self) -> bool {
        !self.hosts.is_empty()
    }

    /// The hosts that can be reached.
    #[must_use]
    pub fn hosts(&self) -> Vec<String> {
        self.hosts.iter().cloned().collect()
    }
}

/// Whether this is a complete name in its usual form, and not an address.
fn is_host(name: &str) -> bool {
    let is_label = |label: &str| {
        let is_plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        !label.is_empty() && label.chars().all(is_plain)
    };
    let last = name.rsplit('.').next().unwrap_or_default();
    name.len() <= 253
        && name.contains('.')
        && name.split('.').all(is_label)
        && last.starts_with(|c: char| c.is_ascii_lowercase())
}

/// The real internet.
#[derive(Default)]
struct Internet {
    authorities: OnceLock<Vec<Vec<u8>>>,
}

impl Outside for Internet {
    fn look_up<'a>(&'a self, host: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        Box::pin(async move {
            let found = lookup_host((host, 443)).await?;
            Ok(found.map(|address| address.ip()).collect())
        })
    }

    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
        Box::pin(TcpStream::connect(address))
    }

    fn authorities(&self) -> Vec<Vec<u8>> {
        let load = || {
            let found = rustls_native_certs::load_native_certs().certs;
            found.into_iter().map(|one| one.as_ref().to_vec()).collect()
        };
        self.authorities.get_or_init(load).clone()
    }
}
