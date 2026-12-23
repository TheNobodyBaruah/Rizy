use crate::{
    Assembler, Body, BoxFuture, Completion, Event, HttpRequest, HttpResponse, ModelDescriptor,
    Provider, ProviderError, Request, SseReader, StopReason, Transport, Usage, anthropic,
    assembler::Interrupted, compile, openai,
};
use harness_types::secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{fmt, net::IpAddr, sync::Arc, time::Duration};
use tokio::sync::mpsc;

/// The API a provider speaks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WireFormat {
    /// OpenAI's chat completions, as copied by many other providers and local servers.
    OpenaiCompatible,
    /// Anthropic's Messages API.
    Anthropic,
}

/// One provider in the user's configuration. A new one needs an entry here and no code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Endpoint {
    /// The name its models start with.
    pub name: String,
    /// The API it speaks.
    pub format: WireFormat,
    /// URL up to and including the version, such as `https://host/v1`.
    pub base_url: String,
    /// The environment variable that holds the API key, if one is needed.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Whether it is self-hosted, so proprietary data may go there (FR-3.6). Servers on this
    /// machine count as local without it.
    #[serde(default)]
    pub local: bool,
}

impl Endpoint {
    /// Whether data sent here stays under the user's control.
    #[must_use]
    pub fn is_local(&self) -> bool {
        self.local || is_loopback(&self.base_url)
    }
}

/// An API key. It is never printed.
#[derive(Clone)]
pub struct ApiKey(String);

impl ApiKey {
    /// Wraps a key.
    #[must_use]
    pub fn new(key: impl Into<String>) -> Self {
        Self(key.into())
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ApiKey([REDACTED])")
    }
}

/// A provider reached over HTTP.
pub struct HttpProvider {
    endpoint: Endpoint,
    key: Option<ApiKey>,
    models: Vec<ModelDescriptor>,
    transport: Arc<dyn Transport>,
}

impl HttpProvider {
    /// Combines an endpoint, its key and its models.
    ///
    /// # Errors
    /// Returns [`ProviderError::Unauthorized`] if the key would be sent unencrypted to another
    /// machine.
    pub fn new(
        endpoint: Endpoint,
        key: Option<ApiKey>,
        models: Vec<ModelDescriptor>,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, ProviderError> {
        if key.is_some() && !keeps_key_private(&endpoint.base_url) {
            return Err(ProviderError::Unauthorized(format!(
                "{} is not HTTPS, so the API key would be sent unencrypted",
                endpoint.base_url
            )));
        }
        Ok(Self {
            endpoint,
            key,
            models,
            transport,
        })
    }
}

impl HttpProvider {
    async fn run(
        &self,
        request: &Request,
        events: mpsc::Sender<Event>,
    ) -> Result<Completion, ProviderError> {
        let model = self.models.iter().find(|model| model.id == request.model);
        let model = model.ok_or_else(|| ProviderError::UnknownModel(request.model.clone()))?;
        let mut out = Assembler::new(model.id.clone(), events);
        let mut response = tokio::select! {
                   response = self.transport.send(self.request(model, request)) => {
                       response.map_err(|error| if error.sent {
        ProviderError::NoReply(error.message)
        } else {
        ProviderError::Unreachable(error.message)
        })?
                   }
                   () = out.closed() => return Ok(out.abort(Interrupted::ConsumerGone, None)),
               };
        if response.status != 200 {
            return Err(refusal(&mut response).await);
        }
        let mut decoder = match self.endpoint.format {
            WireFormat::OpenaiCompatible => Decoder::Openai(openai::Decoder::default()),
            WireFormat::Anthropic => Decoder::Anthropic(anthropic::Decoder::default()),
        };
        let mut reader = SseReader::default();
        loop {
            let chunk = tokio::select! {
                chunk = response.body.next() => chunk,
                () = out.closed() => return Ok(out.abort(Interrupted::ConsumerGone, decoder.usage())),
            };
            let bytes = match chunk {
                Ok(Some(bytes)) => bytes,
                end => {
                    // Complete once the provider has said why it stopped, however the connection ends.
                    return Ok(match (decoder.stop_reason(&out), end) {
                        (Some(reason), _) => out.finish(reason, decoder.usage()),
                        (None, Err(error)) => out.abort(error, decoder.usage()),
                        (None, _) => out.abort("the stream ended early", decoder.usage()),
                    });
                }
            };
            for data in reader.push(&bytes) {
                if let Err(reason) = decoder.event(&data, &mut out).await {
                    return Ok(out.abort(reason, decoder.usage()));
                }
            }
        }
    }

    fn request(&self, model: &ModelDescriptor, request: &Request) -> HttpRequest {
        let messages = compile(&request.messages, &model.id);
        let key = self.key.as_ref().map(|key| key.0.as_str());
        let (path, headers, body) = match self.endpoint.format {
            WireFormat::OpenaiCompatible => (
                openai::PATH,
                key.map(openai::headers),
                openai::body(model, request, &messages),
            ),
            WireFormat::Anthropic => (
                anthropic::PATH,
                key.map(anthropic::headers),
                anthropic::body(model, request, &messages),
            ),
        };
        HttpRequest {
            method: "POST",
            url: format!("{}{path}", self.endpoint.base_url.trim_end_matches('/')),
            headers: headers.unwrap_or_default(),
            body: body.to_string(),
        }
    }
}

enum Decoder {
    Openai(openai::Decoder),
    Anthropic(anthropic::Decoder),
}

impl Decoder {
    async fn event(&mut self, data: &str, out: &mut Assembler) -> Result<(), Interrupted> {
        match self {
            Self::Openai(decoder) => decoder.event(data, out).await,
            Self::Anthropic(decoder) => decoder.event(data, out).await,
        }
    }

    fn usage(&self) -> Option<Usage> {
        match self {
            Self::Openai(decoder) => decoder.usage,
            Self::Anthropic(decoder) => decoder.usage,
        }
    }

    fn stop_reason(&self, out: &Assembler) -> Option<StopReason> {
        match self {
            Self::Openai(decoder) => decoder.stop_reason(out),
            Self::Anthropic(decoder) => decoder.stop_reason(),
        }
    }
}

/// Whether requests are encrypted or never leave this machine.
fn keeps_key_private(base_url: &str) -> bool {
    base_url.starts_with("https://") || is_loopback(base_url)
}

fn is_loopback(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Reads a short body. Longer ones are cut off, and so is a body that breaks.
pub(crate) async fn read_all(body: &mut dyn Body) -> String {
    const LIMIT: usize = 1 << 20;
    let mut bytes = Vec::new();
    while bytes.len() < LIMIT
        && let Ok(Some(more)) = body.next().await
    {
        bytes.extend(more);
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The human-readable part of a provider's error, without any credential it repeats.
pub(crate) fn explain(error: &Value) -> String {
    let places = ["/error/message", "/message", "/detail", "/error"];
    let text = places
        .iter()
        .find_map(|place| error.pointer(place)?.as_str());
    let text = text.map_or_else(|| error.to_string(), Into::into);
    secrets::redact(&text).chars().take(1000).collect()
}

/// Turns an HTTP error into a typed one.
async fn refusal(response: &mut HttpResponse) -> ProviderError {
    let body = read_all(&mut *response.body).await;
    let message = explain(&serde_json::from_str(&body).unwrap_or(Value::String(body)));
    let lower = message.to_lowercase();
    let too_long = ["context length", "context window", "prompt is too long"];
    match response.status {
        401 | 403 => ProviderError::Unauthorized(message),
        status @ (429 | 503 | 529) => {
            let header = response
                .headers
                .iter()
                .find(|(name, _)| name == "retry-after");
            let seconds = header.and_then(|(_, value)| value.parse().ok());
            ProviderError::RateLimited {
                status,
                message,
                retry_after: seconds.map(Duration::from_secs),
            }
        }
        400 | 413 if too_long.iter().any(|words| lower.contains(words)) => {
            ProviderError::ContextOverflow(message)
        }
        status => ProviderError::Rejected { status, message },
    }
}

impl Provider for HttpProvider {
    fn models(&self) -> &[ModelDescriptor] {
        &self.models
    }

    fn stream<'a>(
        &'a self,
        request: &'a Request,
        events: mpsc::Sender<Event>,
    ) -> BoxFuture<'a, Result<Completion, ProviderError>> {
        Box::pin(self.run(request, events))
    }
}
