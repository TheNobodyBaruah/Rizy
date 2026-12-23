//! Headless modes and the `rizy` command (FR-11.2).
//!
//! Exit codes: 0 success, 1 problems found, 2 unusable arguments or configuration, 3 routing
//! refusal.

use clap::{Args, Parser, Subcommand};
use harness_team::{
    route::{Ask, Catalogue, DataClass, ModelId, Need, Origin, Pin, Policy, Router},
    sandbox::{Kind, Project, TrustStore},
};
use std::{
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::ExitCode,
};

const PROBLEMS: u8 = 1;
const UNUSABLE: u8 = 2;
const REFUSED: u8 = 3;

/// An agent harness for drug discovery.
#[derive(Parser)]
#[command(name = "rizy", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Shows and checks how models are chosen. Never uses the network.
    #[command(subcommand)]
    Route(Route),
    /// Shows what the project in this folder would change about Rizy, and asks whether to allow it.
    ///
    /// This is a consent, not a sandbox. It ends when any of the files changes.
    Trust(Trust),
}

#[derive(Args)]
struct Trust {
    /// Allows it without asking. Without a terminal, the answer is otherwise no.
    #[arg(long, conflicts_with = "remove")]
    yes: bool,
    /// Takes an earlier consent back.
    #[arg(long)]
    remove: bool,
}

#[derive(Subcommand)]
enum Route {
    /// Shows which model a turn would use, and why.
    Explain(Explain),
    /// Reports policy rules that can never work with the configured models.
    Validate,
}

#[derive(Args)]
struct Explain {
    /// The kind of work, such as plan, structural or `tool_loop`.
    #[arg(long)]
    stage: Option<String>,
    /// How sensitive the data is: public, internal or proprietary.
    #[arg(long)]
    data_class: Option<DataClass>,
    /// What the model must offer, such as vision or context>=200k.
    #[arg(long, value_delimiter = ',')]
    require: Vec<Need>,
    /// A model for this call only: vendor/name, vendor/*, caps:[...] or `max_cost_per_mtok:N`.
    #[arg(long)]
    model: Option<Pin>,
    /// The agent role that is asking.
    #[arg(long)]
    role: Option<String>,
    /// The model whose work is being reviewed.
    #[arg(long)]
    producer: Option<ModelId>,
    /// Prints the decision as JSON.
    #[arg(long)]
    json: bool,
}

/// Where the configuration files are.
struct Files {
    providers: PathBuf,
    user: PathBuf,
    workspace: PathBuf,
    trust: TrustStore,
}

fn main() -> ExitCode {
    let done = match Cli::parse().command {
        Command::Route(command) => route(command),
        Command::Trust(command) => trust(&command),
    };
    match done {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("rizy: {message}");
            ExitCode::from(UNUSABLE)
        }
    }
}

fn trust(command: &Trust) -> Result<u8, String> {
    let store = TrustStore::new(&home()?);
    let text = |error: &dyn ToString| error.to_string();
    let Some(project) = project()? else {
        println!("The folder .rizy here is your own, not a project's.");
        return Ok(0);
    };
    if command.remove {
        store.forget(&project).map_err(|error| text(&error))?;
        println!("The project's settings are ignored from now on.");
        return Ok(0);
    }
    if project.items().is_empty() {
        println!("This project brings nothing along for Rizy.");
        return Ok(0);
    }
    println!("{} contains:", project.folder().display());
    for item in project.items() {
        let kind = match item.kind {
            Kind::Settings => "settings",
            Kind::Prompt => "prompt",
            Kind::Code => "code",
        };
        // Escaped, because a name could otherwise change what the terminal shows.
        let name = item.name.escape_debug();
        println!("  {kind:9} .rizy/{name} ({} bytes)", item.bytes);
    }
    let has = |kind| project.items().iter().any(|item| item.kind == kind);
    if has(Kind::Code) {
        eprintln!("rizy: code is not run just because you trust the project");
    }
    if project
        .items()
        .iter()
        .any(|item| item.name == "providers.toml")
    {
        eprintln!("rizy: its providers.toml is never used; only your own can name providers");
    }
    if store
        .check(&project)
        .map_err(|error| text(&error))?
        .is_some()
    {
        println!("You already trust this.");
        return Ok(0);
    }
    if !command.yes && !asked()? {
        println!("Not trusted. Its settings are ignored.");
        return Ok(PROBLEMS);
    }
    store.trust(&project).map_err(|error| text(&error))?;
    println!("Trusted, until one of these files changes.");
    Ok(0)
}

/// The project in this folder, unless `.rizy` here is Rizy's own folder. That is so in the user's
/// home folder.
fn project() -> Result<Option<Project>, String> {
    let own = home()?.canonicalize();
    let here = Path::new(".rizy").canonicalize();
    if let (Ok(own), Ok(here)) = (own, here)
        && own == here
    {
        return Ok(None);
    }
    let project = Project::inspect(Path::new("."));
    project.map(Some).map_err(|error| error.to_string())
}

/// Asks the user. If nobody is there to answer, the answer is no.
fn asked() -> Result<bool, String> {
    let (stdin, mut stdout) = (io::stdin(), io::stdout());
    if !stdin.is_terminal() || !stdout.is_terminal() {
        return Ok(false);
    }
    print!("Look at these files first. Do you trust them? [y/N] ");
    let mut answer = String::new();
    let done = stdout.flush().and_then(|()| stdin.read_line(&mut answer));
    done.map_err(|error| error.to_string())?;
    let answer = answer.trim().to_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Rizy's own folder.
fn home() -> Result<PathBuf, String> {
    match env::var_os("RIZY_HOME") {
        Some(home) => Ok(home.into()),
        None => Ok(env::home_dir()
            .ok_or("no home directory; set RIZY_HOME")?
            .join(".rizy")),
    }
}

fn route(command: Route) -> Result<u8, String> {
    let files = Files::locate()?;
    let router = files.router()?;
    match command {
        Route::Explain(args) => {
            let decision = router.resolve(&Ask {
                stage: args.stage,
                data_class: args.data_class,
                require: args.require,
                per_call: args.model,
                session: None,
                role: args.role,
                producer: args.producer,
                spent: Vec::new(),
            });
            if args.json {
                let json = serde_json::to_string_pretty(&decision).map_err(|e| e.to_string())?;
                println!("{json}");
            } else {
                print!("{decision}");
            }
            Ok(if decision.outcome.is_ok() { 0 } else { REFUSED })
        }
        Route::Validate => {
            let problems = router.validate();
            for problem in &problems {
                let file = match problem.origin {
                    Origin::User => &files.user,
                    Origin::Workspace => &files.workspace,
                };
                println!("{}: {problem}", file.display());
            }
            if problems.is_empty() {
                println!("No problems found.");
            }
            Ok(if problems.is_empty() { 0 } else { PROBLEMS })
        }
    }
}

impl Files {
    fn locate() -> Result<Self, String> {
        let home = home()?;
        Ok(Self {
            providers: home.join("providers.toml"),
            user: home.join("policy.toml"),
            workspace: PathBuf::from(".rizy/policy.toml"),
            trust: TrustStore::new(&home),
        })
    }

    fn router(&self) -> Result<Router, String> {
        let at = |path: &Path, error: &dyn ToString| {
            format!("{}: {}", path.display(), error.to_string())
        };
        let catalogue = Catalogue::from_toml(&read(&self.providers)?);
        let catalogue = catalogue.map_err(|error| at(&self.providers, &error))?;
        if catalogue.models.is_empty() {
            eprintln!(
                "rizy: no models are configured in {}",
                self.providers.display()
            );
        }
        let policy =
            |path: &Path, text: &str| Policy::from_toml(text).map_err(|error| at(path, &error));
        Ok(Router::new(
            catalogue,
            policy(&self.user, &read(&self.user)?)?,
            policy(&self.workspace, &self.project_policy()?)?,
        ))
    }
}

impl Files {
    /// The project's policy if the user trusts the project, or else nothing.
    fn project_policy(&self) -> Result<String, String> {
        let text = |error: &dyn ToString| error.to_string();
        let project = project()?.filter(|project| !project.items().is_empty());
        let Some(project) = project else {
            return Ok(String::new());
        };
        let trusted = self.trust.check(&project).map_err(|error| text(&error))?;
        let Some(trusted) = trusted else {
            eprintln!(
                "rizy: this project has its own settings, which are ignored. \
                 To look at them and allow them, run `rizy trust`."
            );
            return Ok(String::new());
        };
        let policy = trusted.read("policy.toml").map_err(|error| text(&error))?;
        String::from_utf8(policy.unwrap_or_default()).map_err(|error| text(&error))
    }
}

/// The file's contents, or nothing if there is no such file.
fn read(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other.map_err(|error| format!("{}: {error}", path.display())),
    }
}
