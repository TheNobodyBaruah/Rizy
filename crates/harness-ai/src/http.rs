//! HTTP as the adapters need it, behind a trait so tests can replay recordings.

use crate::BoxFuture;
use std::{error::Error, fmt, time::Duration};

/// A request to a provider.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// `GET` or `POST`.
    pub method: &'static str,
    /// Full URL.
    pub url: String,
    /// Header names and values.
    pub headers: Vec<(String, String)>,
    /// JSON body; empty for `GET`.
    pub body: String,
}

/// Leaves out the header values, which include the API key.
impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} {}", self.method, self.url, self.body)
    }
}

/// The start of a response. The rest arrives through `body`.
pub struct HttpResponse {
    /// Status code.
    pub status: u16,
    /// Header names, in lower case, and values.
    pub headers: Vec<(String, String)>,
    /// The body, as it arrives.
    pub body: Box<dyn Body>,
}

/// A response body that is still arriving.
pub trait Body: Send {
    /// The next piece, or `None` at the end.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>>;
}

/// The connection could not be made or broke.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct TransportError {
    /// What happened.
    pub message: String,
    /// Whether the request may have reached the provider.
    pub sent: bool,
}

/// Sends requests.
pub trait Transport: Send + Sync {
    /// Sends `request` and returns once the response has started.
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>>;
}

/// The real network.
#[derive(Clone, Debug)]
pub struct HttpTransport {
    client: reqwest::Client,
}

impl HttpTransport {
    /// Prepares a client.
    ///
    /// # Errors
    /// Returns an error if TLS cannot be set up.
    pub fn new() -> Result<Self, TransportError> {
        let client = reqwest::Client::builder()
            // A redirect could carry the API key to another host.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            // Between reads, not in total: models can think for a while before answering.
            .read_timeout(Duration::from_secs(300))
            .build()
            .map_err(describe)?;
        Ok(Self { client })
    }
}

impl Transport for HttpTransport {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            let mut builder = match request.method {
                "GET" => self.client.get(&request.url),
                _ => self
                    .client
                    .post(&request.url)
                    .header("content-type", "application/json"),
            };
            for (name, value) in request.headers {
                builder = builder.header(name, value);
            }
            let response = builder.body(request.body).send().await.map_err(describe)?;
            let text = |value: &reqwest::header::HeaderValue| {
                String::from_utf8_lossy(value.as_bytes()).into_owned()
            };
            Ok(HttpResponse {
                status: response.status().as_u16(),
                headers: response
                    .headers()
                    .iter()
                    .map(|(n, v)| (n.to_string(), text(v)))
                    .collect(),
                body: Box::new(response),
            })
        })
    }
}

impl Body for reqwest::Response {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async { Ok(self.chunk().await.map_err(describe)?.map(Into::into)) })
    }
}

/// The error with its causes, since the outermost one rarely says what happened.
#[allow(clippy::needless_pass_by_value, reason = "used with map_err")]
fn describe(error: reqwest::Error) -> TransportError {
    let sent = !error.is_connect() && !error.is_builder();
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(inner) = cause {
        text = format!("{text}: {inner}");
        cause = inner.source();
    }
    TransportError {
        message: text,
        sent,
    }
}
