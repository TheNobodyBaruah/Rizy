//! Records real provider traffic for the offline tests (FR-2.6). Run by hand:
//!
//! `cargo run -p harness-ai --example record -- nvidia/thinkingmachines/inkling-2-mini`
//!
//! The API key comes from the environment or from `.env` in the project folder, which git ignores.
//! It sends up to four short requests, removes credentials and writes `tests/recordings/`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../tests/conformance/mod.rs"]
mod conformance;

use conformance::{Scenario, check_live, recording_path, transport::Recorder};
use harness_ai::{ApiKey, Catalogue, HttpProvider, HttpTransport, ModelId};
use harness_types::secrets::redact;
use std::{
    env, fs,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};

/// How often a busy provider is asked, and how long to wait in between.
const ATTEMPTS: u32 = 4;
const PAUSE: Duration = Duration::from_secs(30);

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match record().await {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(problem) => {
            eprintln!("{problem}");
            ExitCode::FAILURE
        }
    }
}

/// Adds the variables in the project's `.env` file, if there is one, to those already set.
fn read_env_file() -> Result<(), String> {
    match dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/../../.env")) {
        Err(dotenvy::Error::Io(error)) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("could not open .env: {error}"))
        }
        Err(error) if !error.not_found() => {
            // The error itself can quote the line, and with it the key.
            Err("could not read .env: each line must look like NAME=value".into())
        }
        _ => Ok(()),
    }
}

async fn record() -> Result<bool, String> {
    read_env_file()?;
    let catalogue = Catalogue::from_toml(include_str!("providers.toml")).unwrap();
    let known: Vec<_> = catalogue.models.iter().map(|m| m.id.to_string()).collect();
    let usage = format!("usage: record <model>, one of: {}", known.join(", "));
    let id: ModelId = env::args()
        .nth(1)
        .ok_or(&usage)?
        .parse()
        .map_err(|_| &usage)?;
    let model = catalogue
        .models
        .into_iter()
        .find(|m| m.id == id)
        .ok_or(&usage)?;
    let endpoint = catalogue
        .providers
        .into_iter()
        .find(|p| p.name == id.vendor())
        .ok_or(&usage)?;
    let variable = endpoint.api_key_env.clone().unwrap_or_default();
    let key = env::var(&variable)
        .ok()
        .filter(|key| !key.trim().is_empty());
    let key = key.ok_or_else(|| {
        format!("add {variable}=your-key to the .env file in the project folder first")
    })?;
    let network = Arc::new(HttpTransport::new().map_err(|e| e.to_string())?);

    let mut all_good = true;
    for scenario in Scenario::ALL.into_iter().filter(|s| s.is_recorded(&model)) {
        let path = recording_path(&id, scenario);
        if path.exists() {
            println!("{scenario:?}: already saved; delete the file to record it again");
            continue;
        }
        let mut attempt = 1;
        let (recording, problems) = loop {
            println!("{scenario:?}: asking {id} (can take several minutes)...");
            let started = Instant::now();
            let recorder = Recorder {
                inner: network.clone(),
                recording: Arc::default(),
            };
            let recording = recorder.recording.clone();
            let key = Some(ApiKey::new(key.trim()));
            let provider = HttpProvider::new(
                endpoint.clone(),
                key,
                vec![model.clone()],
                Arc::new(recorder),
            )
            .map_err(|e| e.to_string())?;
            let result = check_live(scenario, &model, &provider).await;
            let seconds = started.elapsed().as_secs();
            let error = match result {
                Ok(problems) => {
                    println!("  answered after {seconds}s");
                    break (recording, problems);
                }
                Err(error) => error,
            };
            println!("  failed after {seconds}s, nothing saved: {error}");
            let status = recording.lock().unwrap().exchanges.last().map(|exchange| {
                let body = exchange.response.chunks.concat();
                let body = redact(&body);
                println!(
                    "  status {}: {}",
                    exchange.response.status,
                    body.chars().take(500).collect::<String>()
                );
                exchange.response.status
            });
            if !matches!(status, Some(429 | 503)) || attempt == ATTEMPTS {
                println!("  stopped here; run the command again later to continue");
                return Ok(false);
            }
            attempt += 1;
            println!("  trying again in {} seconds", PAUSE.as_secs());
            tokio::time::sleep(PAUSE).await;
        };
        fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        recording
            .lock()
            .unwrap()
            .save(&path)
            .map_err(|e| e.to_string())?;
        println!("  saved {}", path.file_name().unwrap().display());
        for problem in &problems {
            println!("  problem: {problem}");
        }
        all_good &= problems.is_empty();
    }
    Ok(all_good)
}
