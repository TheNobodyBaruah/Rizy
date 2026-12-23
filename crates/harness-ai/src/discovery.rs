use crate::{
    Endpoint, HttpRequest, ModelDescriptor, Transport, TransportError, WireFormat,
    endpoint::read_all,
};
use serde::Deserialize;
use std::{collections::BTreeSet, time::Duration};
use tokio::time::timeout;

/// Small enough for any model still in use.
const ASSUMED_CONTEXT: u32 = 4096;

/// Where local model servers listen by default: name and base URL.
pub const LOCAL_SERVERS: &[(&str, &str)] = &[
    ("ollama", "http://127.0.0.1:11434/v1"),
    ("vllm", "http://127.0.0.1:8000/v1"),
    ("llamacpp", "http://127.0.0.1:8080/v1"),
    ("sglang", "http://127.0.0.1:30000/v1"),
];

/// Asks each server for its models (FR-2.4). Servers that do not answer are left out.
///
/// The descriptors claim no capabilities, since these servers do not report any, and a small
/// context window unless the server states one.
pub async fn discover(
    transport: &dyn Transport,
    servers: &[(&str, &str)],
) -> Vec<(Endpoint, Vec<ModelDescriptor>)> {
    let mut found = Vec::new();
    for (name, url) in servers {
        let answer = timeout(Duration::from_secs(2), list(transport, name, url)).await;
        // No server on a default port is the normal case, not a failure.
        let Ok(Ok(models)) = answer else { continue };
        let endpoint = Endpoint {
            name: (*name).into(),
            format: WireFormat::OpenaiCompatible,
            base_url: (*url).into(),
            api_key_env: None,
            local: true,
        };
        found.push((endpoint, models));
    }
    found
}

#[derive(Deserialize)]
struct Listing {
    data: Vec<Listed>,
}

#[derive(Deserialize)]
struct Listed {
    id: String,
    /// Reported by vLLM and SGLang.
    max_model_len: Option<u32>,
}

async fn list(
    transport: &dyn Transport,
    name: &str,
    url: &str,
) -> Result<Vec<ModelDescriptor>, TransportError> {
    let url = format!("{url}/models");
    let request = HttpRequest {
        method: "GET",
        url,
        headers: vec![],
        body: String::new(),
    };
    let mut response = transport.send(request).await?;
    let body = read_all(&mut *response.body).await;
    let listing: Listing = serde_json::from_str(&body).map_err(|error| TransportError {
        message: error.to_string(),
        sent: true,
    })?;
    let describe = |model: Listed| {
        Some(ModelDescriptor {
            id: format!("{name}/{}", model.id).parse().ok()?,
            capabilities: BTreeSet::new(),
            context_window: model
                .max_model_len
                .filter(|n| *n > 0)
                .unwrap_or(ASSUMED_CONTEXT),
            usd_per_mtok_in: 0.0,
            usd_per_mtok_out: 0.0,
        })
    };
    Ok(listing.data.into_iter().filter_map(describe).collect())
}
