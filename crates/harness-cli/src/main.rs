//! Headless modes and the `rizy` command (FR-11.2).
//!
//! Exit codes: 0 success, 1 problems found, 2 unusable arguments or configuration, 3 routing
//! refusal.

use clap::{Args, Parser, Subcommand};
use harness_team::route::{Ask, Catalogue, DataClass, ModelId, Need, Origin, Pin, Policy, Router};
use std::{
    env, fs, io,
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
}

fn main() -> ExitCode {
    let Command::Route(command) = Cli::parse().command;
    match run(command) {
        Ok(code) => ExitCode::from(code),
        Err(message) => {
            eprintln!("rizy: {message}");
            ExitCode::from(UNUSABLE)
        }
    }
}

fn run(command: Route) -> Result<u8, String> {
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
        let home = match env::var_os("RIZY_HOME") {
            Some(home) => PathBuf::from(home),
            None => env::home_dir()
                .ok_or("no home directory; set RIZY_HOME")?
                .join(".rizy"),
        };
        Ok(Self {
            providers: home.join("providers.toml"),
            user: home.join("policy.toml"),
            workspace: PathBuf::from(".rizy/policy.toml"),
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
            |path: &Path| Policy::from_toml(&read(path)?).map_err(|error| at(path, &error));
        Ok(Router::new(
            catalogue,
            policy(&self.user)?,
            policy(&self.workspace)?,
        ))
    }
}

/// The file's contents, or nothing if there is no such file.
fn read(path: &Path) -> Result<String, String> {
    match fs::read_to_string(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other.map_err(|error| format!("{}: {error}", path.display())),
    }
}
