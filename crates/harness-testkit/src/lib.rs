//! Recorded provider traffic, so tests need no network, keys or spend (FR-2.6).

use harness_types::secrets;
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, fs, io, path::Path};

/// An HTTP request as a provider adapter sends it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// HTTP method.
    pub method: String,
    /// Full URL, including the query.
    pub url: String,
    /// Header names and values, in order.
    pub headers: Vec<(String, String)>,
    /// Request body.
    pub body: String,
}

/// An HTTP response as the provider returned it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Header names and values, in order.
    pub headers: Vec<(String, String)>,
    /// The body in the pieces it arrived in, so streaming boundaries are reproduced.
    pub chunks: Vec<String>,
}

/// A request and the response it received.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    /// What was sent.
    pub request: Request,
    /// What came back.
    pub response: Response,
}

/// A recorded session with one provider, stored as a JSON file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recording {
    /// Exchanges in the order they happened.
    pub exchanges: Vec<Exchange>,
}

/// Why a recording could not be saved, loaded or replayed.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The recording contains a credential.
    #[error("exchange {exchange} contains a credential ({kind}) in its {place}")]
    Secret {
        /// Index of the exchange.
        exchange: usize,
        /// The kind of credential.
        kind: &'static str,
        /// The part of the exchange it is in.
        place: &'static str,
    },
    /// The request differs from the one recorded at this point.
    #[error("request does not match the recording\nexpected: {expected:?}\n  actual: {actual:?}")]
    Mismatch {
        /// The recorded request.
        expected: Box<Request>,
        /// The request that was made, with credentials removed.
        actual: Box<Request>,
    },
    /// More requests were made than were recorded.
    #[error("no recorded exchange left for {method} {url}")]
    Exhausted {
        /// Method of the extra request.
        method: String,
        /// URL of the extra request, with credentials removed.
        url: String,
    },
    /// Some recorded exchanges were never requested.
    #[error("{0} recorded exchanges were never requested")]
    Unused(usize),
    /// The file could not be read or written.
    #[error("recording file: {0}")]
    Io(#[from] io::Error),
    /// The file is not a valid recording.
    #[error("recording format: {0}")]
    Format(#[from] serde_json::Error),
}

impl Recording {
    /// Removes credentials, checks that none are left, and writes the file.
    ///
    /// # Errors
    /// Returns [`Error::Secret`] without writing if a credential survives scrubbing.
    pub fn save(&self, path: &Path) -> Result<(), Error> {
        let exchanges = self.exchanges.iter().map(|e| Exchange {
            request: scrub_request(&e.request),
            response: Response {
                status: e.response.status,
                headers: scrub_headers(&e.response.headers),
                chunks: e
                    .response
                    .chunks
                    .iter()
                    .map(|c| secrets::redact(c).into())
                    .collect(),
            },
        });
        let clean = Self {
            exchanges: exchanges.collect(),
        };
        clean.check()?;
        fs::write(path, serde_json::to_string_pretty(&clean)? + "\n")?;
        Ok(())
    }

    /// Reads a file, refusing one that contains a credential.
    ///
    /// # Errors
    /// Returns [`Error::Secret`] if it does, or an I/O or format error.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let recording: Self = serde_json::from_slice(&fs::read(path)?)?;
        recording.check()?;
        Ok(recording)
    }

    fn check(&self) -> Result<(), Error> {
        for (exchange, Exchange { request, response }) in self.exchanges.iter().enumerate() {
            let parts = [
                ("request URL", secrets::find(&request.url)),
                ("request headers", find_in_headers(&request.headers)),
                ("request body", secrets::find(&request.body)),
                ("response headers", find_in_headers(&response.headers)),
                // Joined, because a credential can arrive split across chunks.
                ("response body", secrets::find(&response.chunks.concat())),
            ];
            for (place, found) in parts {
                if let Some(kind) = found {
                    return Err(Error::Secret {
                        exchange,
                        kind,
                        place,
                    });
                }
            }
        }
        Ok(())
    }

    /// Starts replaying from the first exchange.
    #[must_use]
    pub fn replay(self) -> Replay {
        Replay {
            left: self.exchanges.into(),
        }
    }
}

fn find_in_headers(headers: &[(String, String)]) -> Option<&'static str> {
    headers.iter().find_map(|(name, value)| {
        if secrets::is_sensitive_header(name) && value != secrets::REDACTED {
            Some("credential header")
        } else {
            secrets::find(value)
        }
    })
}

fn scrub_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    let scrub = |(name, value): &(String, String)| {
        let value = if secrets::is_sensitive_header(name) {
            secrets::REDACTED.into()
        } else {
            secrets::redact(value).into()
        };
        (name.clone(), value)
    };
    headers.iter().map(scrub).collect()
}

fn scrub_request(request: &Request) -> Request {
    Request {
        method: request.method.clone(),
        url: secrets::redact(&request.url).into(),
        headers: scrub_headers(&request.headers),
        body: secrets::redact(&request.body).into(),
    }
}

/// Answers requests from a recording, in order. It never touches the network.
#[derive(Debug)]
pub struct Replay {
    left: VecDeque<Exchange>,
}

impl Replay {
    /// Returns the recorded response if `request` has the recorded method, URL and body.
    ///
    /// # Errors
    /// Returns [`Error::Mismatch`] or [`Error::Exhausted`] otherwise.
    pub fn send(&mut self, request: &Request) -> Result<Response, Error> {
        let actual = scrub_request(request);
        let Some(next) = self.left.pop_front() else {
            return Err(Error::Exhausted {
                method: actual.method,
                url: actual.url,
            });
        };
        // Scrubbed too, so a recording made in memory behaves like one loaded from disk.
        let expected = scrub_request(&next.request);
        let key = |r: &Request| (r.method.clone(), r.url.clone(), r.body.clone());
        if key(&expected) == key(&actual) {
            return Ok(next.response);
        }
        self.left.push_front(next);
        Err(Error::Mismatch {
            expected: Box::new(expected),
            actual: Box::new(actual),
        })
    }

    /// Checks that every recorded exchange was used.
    ///
    /// # Errors
    /// Returns [`Error::Unused`] if some were not.
    pub fn finish(self) -> Result<(), Error> {
        match self.left.len() {
            0 => Ok(()),
            left => Err(Error::Unused(left)),
        }
    }
}
