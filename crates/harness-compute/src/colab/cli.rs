//! Calls the `colab` program. What it prints can hold keys, so nothing leaves here unread.

use crate::BackendError;
use harness_store::secrets;
use std::{
    env, fmt,
    fs::{self, File, OpenOptions},
    io,
    os::unix::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

/// The only version whose answers are known.
const VERSION: &str = "0.8.1";

/// What the program gets to see of our environment: where it finds itself, its settings and the
/// keyring, and how it gets into the internet.
const PASSED: [&str; 14] = [
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "HTTPS_PROXY",
    "https_proxy",
    "NO_PROXY",
    "no_proxy",
    "SSL_CERT_FILE",
    "REQUESTS_CA_BUNDLE",
];

/// How long a command may take.
const LONGEST: Duration = Duration::from_secs(120);

/// The same for asking for a computer. If it were stopped too early, one could be left over that
/// nobody knows. By itself it gives up after a few attempts.
const LONGEST_NEW: Duration = Duration::from_secs(10 * 60);

/// How long to wait before a sign-in that is not there is believed to be missing.
const MOMENT: Duration = Duration::from_millis(500);

/// The most characters of an answer that are passed on.
const MOST_SAID: usize = 300;

pub struct Cli {
    program: PathBuf,
    /// Whether the version was found to be right.
    is_known: Mutex<bool>,
    calls: AtomicU64,
}

/// Why a command did not work.
#[derive(Debug)]
pub enum Trouble {
    /// It never will.
    Never(String),
    /// What it said, unread.
    Said(String),
}

/// A command that runs.
pub struct Started {
    child: Child,
    /// What it says goes here.
    path: PathBuf,
    is_over: bool,
}

impl Cli {
    pub fn new(program: &Path) -> Self {
        Self {
            program: program.into(),
            is_known: Mutex::new(false),
            calls: AtomicU64::new(0),
        }
    }

    /// Runs a command and returns what it says. The program holds `lock` too, so that it stays
    /// locked until the program ends even if Rizy crashes.
    pub fn run(
        &self,
        folder: &Path,
        lock: Option<&File>,
        args: &[&str],
    ) -> Result<String, Trouble> {
        self.check(folder)?;
        let limit = if args.first() == Some(&"new") {
            LONGEST_NEW
        } else {
            LONGEST
        };
        match self.start(folder, lock, args)?.wait(limit) {
            // While another command renews the sign-in, the keyring has none for a moment. Nothing
            // has happened yet, so any command can be repeated.
            Err(Trouble::Said(said)) if asks_to_sign_in(&said) => {
                thread::sleep(MOMENT);
                self.start(folder, lock, args)?.wait(limit)
            }
            result => result,
        }
    }

    /// Other versions could understand commands differently.
    fn check(&self, folder: &Path) -> Result<(), Trouble> {
        let mut is_known = self.is_known.lock().unwrap_or_else(PoisonError::into_inner);
        if *is_known {
            return Ok(());
        }
        let said = self.start(folder, None, &["version"])?.wait(LONGEST)?;
        let mut versions = said
            .lines()
            .filter_map(|line| line.strip_prefix("Version: "));
        let version = versions.next().unwrap_or("unknown").trim().to_owned();
        if version != VERSION {
            return Err(Trouble::Never(format!(
                "Rizy knows version {VERSION} of the `colab` program, and this is {}. Please install \
                 it with `uv tool install google-colab-cli=={VERSION}`",
                clean(&version)
            )));
        }
        *is_known = true;
        Ok(())
    }

    pub fn start(
        &self,
        folder: &Path,
        lock: Option<&File>,
        args: &[&str],
    ) -> Result<Started, Trouble> {
        let number = self.calls.fetch_add(1, Ordering::Relaxed);
        let path = folder.join(format!("said.{}.{number}", std::process::id()));
        let mut options = OpenOptions::new();
        let output = options
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        // Nobody sits at the keyboard. If it asks for a sign-in, it finds the end of the input.
        let input = match lock {
            Some(lock) => Stdio::from(lock.try_clone()?),
            None => Stdio::null(),
        };
        let mut command = Command::new(&self.program);
        // Each job has its own list of sessions, so that no two write to the same one.
        command.arg("--config").arg(folder.join("sessions.json"));
        command.args(args).current_dir(folder).env_clear();
        command.envs(
            PASSED
                .iter()
                .filter_map(|name| Some((name, env::var_os(name)?))),
        );
        // Ctrl-C is for Rizy. It must not reach a program that is just asking for a computer.
        command.process_group(0);
        command
            .stdin(input)
            .stdout(output.try_clone()?)
            .stderr(output);
        let child = command.spawn().map_err(|error| {
            let _ = fs::remove_file(&path);
            match error.kind() {
                io::ErrorKind::NotFound => Trouble::Never(format!(
                    "the `colab` program is not there. Please install it with `uv tool install \
                     google-colab-cli=={VERSION}` and sign in with `colab usage`"
                )),
                _ => error.into(),
            }
        })?;
        Ok(Started {
            child,
            path,
            is_over: false,
        })
    }
}

impl Started {
    /// What it said, if it has ended.
    pub fn over(&mut self) -> Result<Option<Result<String, Trouble>>, Trouble> {
        let Some(status) = self.child.try_wait()? else {
            return Ok(None);
        };
        self.is_over = true;
        let said = fs::read(&self.path)?;
        let said = String::from_utf8_lossy(&said).into_owned();
        // It can say that and nevertheless claim that there are no sessions.
        let is_fine = status.success() && !asks_to_sign_in(&said);
        Ok(Some(if is_fine {
            Ok(said)
        } else {
            Err(Trouble::Said(said))
        }))
    }

    fn wait(mut self, limit: Duration) -> Result<String, Trouble> {
        let until = Instant::now() + limit;
        loop {
            if let Some(over) = self.over()? {
                return over;
            }
            if Instant::now() > until {
                return Err(Trouble::said("it took too long"));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        if !self.is_over {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_file(&self.path);
    }
}

impl Trouble {
    pub fn said(text: &str) -> Self {
        Self::Said(text.into())
    }

    /// Whether Colab has no computer for us, in words that help, and whether it is certain that it
    /// started none.
    pub fn is_full(&self, card: Option<&str>) -> Option<(String, bool)> {
        let Self::Said(said) = self else { return None };
        if said.contains("Allocation refused") {
            return Some((
                "Colab gives out no computer at the moment. You may have too many open, or have \
                 reached a limit for free use. Close notebooks that you do not need, or wait: this can \
                 take a day. You can also cancel the job"
                    .into(),
                true,
            ));
        }
        if said.contains("Backend rejected accelerator") {
            let card = card.unwrap_or("this kind");
            return Some((
                format!(
                    "Colab gives your account no computer with {card} at the moment. Free accounts \
                     get T4 only, and only for a while. Wait, or cancel the job and submit it for \
                     another graphics card or none"
                ),
                true,
            ));
        }
        said.contains("Backend returned HTTP").then(|| {
            let reason = "Colab has no computer at the moment. If you have never used it, open \
                          colab.research.google.com once and accept its terms. Otherwise wait, or \
                          cancel the job";
            (reason.into(), false)
        })
    }
}

impl fmt::Display for Trouble {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Never(reason) => f.write_str(reason),
            Self::Said(said) if asks_to_sign_in(said) => f.write_str(
                "you have to sign in to Colab. Run `colab usage` in a terminal and follow what it \
                 says. If it asks again each time, no keyring is running that could keep the sign-in",
            ),
            Self::Said(said) => match clean(said) {
                said if said.is_empty() => f.write_str("the `colab` program failed and said nothing"),
                said => write!(f, "the `colab` program failed: {said}"),
            },
        }
    }
}

impl From<Trouble> for BackendError {
    fn from(trouble: Trouble) -> Self {
        // Even if it never works like this: the user can change that, and a computer may be running.
        Self::Later(trouble.to_string())
    }
}

impl From<io::Error> for Trouble {
    fn from(error: io::Error) -> Self {
        Self::Said(error.to_string())
    }
}

fn asks_to_sign_in(said: &str) -> bool {
    said.contains("To authorize colab-cli") || said.contains("Enter the authorization code")
}

/// The end of what the program said, without addresses, which can hold keys.
fn clean(said: &str) -> String {
    let is_harmless = |word: &&str| {
        let word = word.to_lowercase();
        let parts = [
            "://",
            "/api/",
            "token",
            "colab.dev",
            "@",
            "code=",
            "secret",
            "authuser",
        ];
        !parts.iter().any(|part| word.contains(part))
    };
    let last = said.lines().rev().find(|line| !line.trim().is_empty());
    let last = last.unwrap_or_default().trim_start_matches("[colab] ");
    let words: Vec<_> = last.split_whitespace().filter(is_harmless).collect();
    let words = words.join(" ");
    secrets::redact(&words).chars().take(MOST_SAID).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This is what version 0.8.1 really said, with other keys.
    #[test]
    fn addresses_and_keys_are_left_out() {
        let said = "[colab] Download failed: HTTPSConnectionPool(host='8080-m-s-1.us-west3.prod.r.colab.dev', \
             port=443): Max retries exceeded with url: /api/contents/content/rizy/done?authuser=0&\
             colab-runtime-proxy-token=eyJhbGciOi&content=1 (Caused by NewConnectionError(\
             \"HTTPSConnection(host='8080-m-s-1.us-west3.prod.r.colab.dev', port=443): Failed to \
             establish a new connection: [Errno 101] Network is unreachable\"))\n";
        let said = clean(said);
        assert!(said.contains("Network is unreachable"), "{said}");
        for part in ["eyJ", "colab.dev", "m-s-1"] {
            assert!(!said.contains(part), "{said}");
        }
    }
}
