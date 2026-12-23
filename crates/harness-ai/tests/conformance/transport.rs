//! Transports that replay canned or recorded traffic, and one that records it.

use harness_ai::{Body, BoxFuture, HttpRequest, HttpResponse, Transport, TransportError};
use harness_testkit::{Exchange, Recording, Replay, Request, Response};
use std::{
    collections::VecDeque,
    mem,
    sync::{Arc, Mutex},
};

type Sent = Result<HttpResponse, TransportError>;

struct Chunks(VecDeque<Vec<u8>>);

impl Body for Chunks {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async { Ok(self.0.pop_front()) })
    }
}

/// Answers every request the same way and remembers the requests.
pub struct Canned {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub chunks: Vec<Vec<u8>>,
    pub seen: Mutex<Vec<HttpRequest>>,
}

impl Canned {
    pub fn new(status: u16, body: &str) -> Self {
        // Seven bytes at a time, so nothing can depend on where the network splits the stream.
        let chunks = body.as_bytes().chunks(7).map(<[u8]>::to_vec).collect();
        Self {
            status,
            headers: vec![],
            chunks,
            seen: Mutex::default(),
        }
    }
}

impl Transport for Canned {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Sent> {
        self.seen.lock().unwrap().push(request);
        let body = Box::new(Chunks(self.chunks.clone().into()));
        let response = HttpResponse {
            status: self.status,
            headers: self.headers.clone(),
            body,
        };
        Box::pin(async { Ok(response) })
    }
}

/// Answers from a recording, and only the recorded requests.
pub struct Replaying(pub Mutex<Replay>);

fn recorded(request: HttpRequest) -> Request {
    Request {
        method: request.method.into(),
        url: request.url,
        headers: request.headers,
        body: request.body,
    }
}

impl Transport for Replaying {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Sent> {
        let sent = match self.0.lock().unwrap().send(&recorded(request)) {
            Err(error) => Err(TransportError {
                message: error.to_string(),
                sent: false,
            }),
            Ok(response) => {
                let chunks = response
                    .chunks
                    .into_iter()
                    .map(String::into_bytes)
                    .collect();
                let body = Box::new(Chunks(chunks));
                Ok(HttpResponse {
                    status: response.status,
                    headers: response.headers,
                    body,
                })
            }
        };
        Box::pin(async { sent })
    }
}

/// Passes requests on and keeps a copy of the traffic.
pub struct Recorder {
    pub inner: Arc<dyn Transport>,
    pub recording: Arc<Mutex<Recording>>,
}

struct Tee {
    inner: Box<dyn Body>,
    recording: Arc<Mutex<Recording>>,
    /// The start of a character whose remaining bytes have not arrived.
    partial: Vec<u8>,
}

impl Body for Tee {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, TransportError>> {
        Box::pin(async {
            let chunk = self.inner.next().await?;
            if let Some(bytes) = &chunk {
                let mut all = mem::take(&mut self.partial);
                all.extend(bytes);
                let whole = match std::str::from_utf8(&all) {
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    _ => all.len(),
                };
                self.partial = all.split_off(whole);
                let text = String::from_utf8_lossy(&all).into_owned();
                let mut recording = self.recording.lock().unwrap();
                recording
                    .exchanges
                    .last_mut()
                    .unwrap()
                    .response
                    .chunks
                    .push(text);
            }
            Ok(chunk)
        })
    }
}

impl Transport for Recorder {
    fn send(&self, request: HttpRequest) -> BoxFuture<'_, Sent> {
        Box::pin(async {
            let copy = recorded(request.clone());
            let mut response = self.inner.send(request).await?;
            // Other headers can identify the account, and no adapter reads them.
            let kept = ["content-type", "retry-after"];
            let headers = response
                .headers
                .iter()
                .filter(|(n, _)| kept.contains(&&**n))
                .cloned();
            let start = Response {
                status: response.status,
                headers: headers.collect(),
                chunks: vec![],
            };
            let exchange = Exchange {
                request: copy,
                response: start,
            };
            self.recording.lock().unwrap().exchanges.push(exchange);
            let recording = Arc::clone(&self.recording);
            response.body = Box::new(Tee {
                inner: response.body,
                recording,
                partial: vec![],
            });
            Ok(response)
        })
    }
}
