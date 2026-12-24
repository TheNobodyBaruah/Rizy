//! The gate between a sandboxed program and the internet (FR-6.6).
//!
//! It is a proxy that opens HTTPS with a certificate authority of its own, which only this one
//! program trusts. So it sees every request, and can put in the keys that the program does not have.

use crate::{
    address::is_public,
    network::{Network, Outside},
    sandbox::{Outbound, Recorder},
};
use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use http_body_util::{Either, Full};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode, Uri,
    body::{Body, Frame, Incoming},
    header::{self, HeaderName, HeaderValue},
    service::service_fn,
    upgrade::OnUpgrade,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use rustls::{
    ClientConfig, RootCertStore, ServerConfig,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName},
};
use std::{
    collections::BTreeSet,
    convert::Infallible,
    env,
    fmt::Write,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, UnixListener},
    sync::Semaphore,
    task::{JoinHandle, JoinSet, spawn_blocking},
    time::timeout,
};
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// How long any single step may take, such as connecting.
const PATIENCE: Duration = Duration::from_secs(30);

/// Connections at the same time.
const CONNECTIONS: usize = 128;

/// Requests of one program. The audit log would otherwise be easy to flood.
const REQUESTS: usize = 10_000;

/// Shorter values would match by chance when they are looked for in answers.
const SHORTEST: usize = 8;

/// About a single connection, so not to be passed on. `Expect` is answered by the gate, and
/// `Alt-Svc` would point the program to other ways that are closed.
const NOT_PASSED_ON: [HeaderName; 10] = [
    header::CONNECTION,
    header::PROXY_AUTHENTICATE,
    header::PROXY_AUTHORIZATION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::EXPECT,
    header::ALT_SVC,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
];

type Error = Box<dyn std::error::Error + Send + Sync>;
type Answer = Response<Either<Masked, Full<Bytes>>>;

/// Lets one program make the requests that the user allows.
pub struct Gate {
    hosts: BTreeSet<String>,
    held: Vec<Held>,
    outside: Arc<dyn Outside>,
    record: Recorder,
    requests: AtomicUsize,
    issuer: Issuer<'static, KeyPair>,
    certificate: String,
    provider: Arc<CryptoProvider>,
    client: Arc<ClientConfig>,
}

/// Where connections to a gate arrive.
pub(crate) enum Door {
    /// In the network of a process sandbox.
    Inside(TcpListener),
    /// Behind the socket of a virtual machine.
    Machine(UnixListener),
}

trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

impl Door {
    async fn accept(&self) -> std::io::Result<Box<dyn Stream>> {
        Ok(match self {
            Self::Inside(listener) => Box::new(listener.accept().await?.0),
            Self::Machine(listener) => Box::new(listener.accept().await?.0),
        })
    }
}

/// A key and what the program gets in its place.
struct Held {
    name: String,
    hosts: BTreeSet<String>,
    placeholder: String,
    value: String,
}

/// Why a request got no answer from its host.
enum Problem {
    /// It is not allowed.
    Refused(String),
    /// It is allowed, but did not work.
    Failed(String),
}

impl Problem {
    fn refused(reason: &str) -> Self {
        Self::Refused(reason.into())
    }

    fn failed(what: &str) -> impl Fn(Error) -> Self {
        move |error| Self::Failed(format!("{what}: {error}"))
    }
}

impl Gate {
    /// Prepares a gate for one program: new placeholders, and a new certificate authority whose key
    /// never leaves the memory of this process.
    ///
    /// # Errors
    /// Returns why that is not possible, such as a key that the user listed but did not set.
    pub fn new(network: &Network, record: Recorder) -> Result<Self, String> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let mut held = Vec::new();
        for secret in &network.secrets {
            let name = &secret.variable;
            let value = env::var(name)
                .map_err(|_| format!("{name} is listed in your settings, but is not set"))?;
            if value.len() < SHORTEST || HeaderValue::from_str(&value).is_err() {
                return Err(format!("{name} is too short or not fit to be sent"));
            }
            let mut random = [0; 16];
            let filled = provider.secure_random.fill(&mut random);
            filled.map_err(|_| "there are no random numbers")?;
            let mut placeholder = String::from("rizy-placeholder-");
            for byte in random {
                let _ = write!(placeholder, "{byte:02x}");
            }
            held.push(Held {
                name: name.clone(),
                hosts: secret.hosts.clone(),
                placeholder,
                value,
            });
        }
        let (issuer, certificate) = authority().map_err(|error| error.to_string())?;
        let mut roots = RootCertStore::empty();
        let known = network.outside.authorities();
        roots.add_parsable_certificates(known.into_iter().map(CertificateDer::from));
        let client = ClientConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()
            .map_err(|error| error.to_string())?;
        let mut client = client.with_root_certificates(roots).with_no_client_auth();
        client.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            hosts: network.hosts.clone(),
            held,
            outside: Arc::clone(&network.outside),
            record,
            requests: AtomicUsize::new(0),
            issuer,
            certificate,
            provider,
            client: Arc::new(client),
        })
    }

    /// The certificate of the authority that the program has to trust, as PEM.
    #[must_use]
    pub fn certificate(&self) -> &str {
        &self.certificate
    }

    /// The variables that stand for keys, with their placeholders.
    pub fn placeholders(&self) -> impl Iterator<Item = (&str, &str)> {
        self.held
            .iter()
            .map(|held| (held.name.as_str(), held.placeholder.as_str()))
    }

    /// The real values, to keep them out of what the program prints.
    pub(crate) fn values(&self) -> impl Iterator<Item = &[u8]> {
        self.held.iter().map(|held| held.value.as_bytes())
    }

    /// Serves the program that connects to `listener`, until this is dropped.
    pub async fn serve(self: Arc<Self>, listener: TcpListener) {
        self.attend(Door::Inside(listener)).await;
    }

    /// The same for either kind of listener.
    pub(crate) async fn attend(self: Arc<Self>, door: Door) {
        let mut connections = JoinSet::new();
        let room = Arc::new(Semaphore::new(CONNECTIONS));
        loop {
            while connections.try_join_next().is_some() {}
            let Ok(place) = Arc::clone(&room).acquire_owned().await else {
                return;
            };
            let Ok(stream) = door.accept().await else {
                // Too many open files, for example. That can pass.
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            };
            let gate = Arc::clone(&self);
            connections.spawn(async move {
                gate.connection(stream).await;
                drop(place);
            });
        }
    }

    /// One connection: a request for a tunnel, and then what is sent through it.
    async fn connection(&self, stream: Box<dyn Stream>) {
        let opened = Mutex::new(None);
        let ask = service_fn(async |mut request: Request<Incoming>| {
            let answer = match self.tunnel(&request) {
                Ok(host) => {
                    let tunnel = (host, hyper::upgrade::on(&mut request));
                    *opened.lock().unwrap_or_else(PoisonError::into_inner) = Some(tunnel);
                    say(StatusCode::OK, "")
                }
                Err(reason) => {
                    let host = request.uri().host().unwrap_or_default().to_owned();
                    self.refuse(request.method(), &host, reason).await
                }
            };
            Ok::<_, Infallible>(answer)
        });
        let served = server().serve_connection(TokioIo::new(stream), ask);
        if served.with_upgrades().await.is_err() {
            return;
        }
        let opened: Option<(String, OnUpgrade)> =
            opened.into_inner().unwrap_or_else(PoisonError::into_inner);
        if let Some((host, tunnel)) = opened
            && let Ok(Ok(tunnel)) = timeout(PATIENCE, tunnel).await
        {
            self.inside(&host, TokioIo::new(tunnel)).await;
        }
    }

    /// Whether a tunnel may be opened, and to which host.
    fn tunnel(&self, request: &Request<Incoming>) -> Result<String, &'static str> {
        if request.method() != Method::CONNECT {
            return Err("only HTTPS is allowed");
        }
        let target = request.uri().authority().ok_or("it names no host")?;
        let host = target.host().to_ascii_lowercase();
        if !self.hosts.contains(&host) {
            return Err("this host is not in sandbox.network.hosts of the user's settings");
        }
        if target.port_u16() != Some(443) {
            return Err("only port 443 is allowed");
        }
        Ok(host)
    }

    /// Everything that is sent through a tunnel.
    async fn inside(&self, host: &str, tunnel: impl AsyncRead + AsyncWrite + Unpin) {
        let Ok(config) = self.pose_as(host) else {
            return;
        };
        let accepted = TlsAcceptor::from(Arc::new(config)).accept(tunnel);
        let Ok(Ok(stream)) = timeout(PATIENCE, accepted).await else {
            return;
        };
        let serve = service_fn(async |request: Request<Incoming>| {
            let method = request.method().clone();
            let answer = match self.forward(host, request).await {
                Ok(answer) => answer,
                Err(Problem::Refused(reason)) => self.refuse(&method, host, &reason).await,
                Err(Problem::Failed(reason)) => say(StatusCode::BAD_GATEWAY, &reason),
            };
            Ok::<_, Infallible>(answer)
        });
        let served = server().serve_connection(TokioIo::new(stream), serve);
        // If it breaks off, the program notices.
        let _ = served.await;
    }

    /// Makes a certificate for a host.
    fn pose_as(&self, host: &str) -> Result<ServerConfig, Error> {
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
        let mut wanted = CertificateParams::new(vec![host.to_owned()])?;
        wanted.distinguished_name.push(DnType::CommonName, "host");
        wanted.use_authority_key_identifier_extension = true;
        wanted.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        wanted.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let certificate = wanted.signed_by(&key, &self.issuer)?;
        let key = PrivatePkcs8KeyDer::from(key.serialize_der());
        let config = ServerConfig::builder_with_provider(Arc::clone(&self.provider))
            .with_safe_default_protocol_versions()?
            .with_no_client_auth();
        let mut config = config.with_single_cert(vec![certificate.der().clone()], key.into())?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(config)
    }

    async fn forward(&self, host: &str, request: Request<Incoming>) -> Result<Answer, Problem> {
        let (mut parts, body) = request.into_parts();
        if [Method::CONNECT, Method::TRACE].contains(&parts.method) {
            return Err(Problem::refused("this method is not allowed"));
        }
        if parts.headers.contains_key(header::UPGRADE) {
            return Err(Problem::refused("only plain requests are allowed"));
        }
        check_target(host, &parts.uri, &parts.headers).map_err(Problem::refused)?;
        for name in NOT_PASSED_ON {
            parts.headers.remove(name);
        }
        let path = parts.uri.path_and_query().map_or("/", |path| path.as_str());
        if self
            .held
            .iter()
            .any(|held| path.contains(&held.placeholder))
        {
            let reason = "a placeholder works only in a header, not in an address";
            return Err(Problem::refused(reason));
        }
        parts.uri = path
            .parse()
            .map_err(|_| Problem::refused("it has no valid address"))?;
        let secrets = self.fill_in(host, &mut parts.headers)?;
        let values: Vec<_> = self
            .held
            .iter()
            .filter(|held| held.hosts.contains(host))
            .map(|held| held.value.clone().into_bytes())
            .collect();
        if !values.is_empty() {
            // In a compressed answer, nobody could find a key.
            let plain = HeaderValue::from_static("identity");
            parts.headers.insert(header::ACCEPT_ENCODING, plain);
        }

        let found = timeout(PATIENCE, self.outside.look_up(host)).await;
        let found =
            found.map_err(|_| Problem::Failed("the host's address was not found".into()))?;
        let found = found.map_err(|error| Problem::failed("the host's address")(error.into()))?;
        if found.iter().any(|address| !is_public(*address)) {
            return Err(Problem::refused(
                "the host's address is not on the internet",
            ));
        }
        self.note(Outbound {
            method: parts.method.to_string(),
            host: host.into(),
            secrets,
            refused: None,
        })
        .await
        .map_err(Problem::Failed)?;

        // To the addresses that were checked. Looking them up again could give others.
        let mut stream = Err(Problem::Failed("the host has no address".into()));
        for address in found {
            let address = SocketAddr::new(address, 443);
            stream = match timeout(PATIENCE, self.outside.connect(address)).await {
                Ok(Ok(stream)) => Ok(stream),
                Ok(Err(error)) => Err(Problem::failed("connecting")(error.into())),
                Err(_) => Err(Problem::Failed("the host does not answer".into())),
            };
            if stream.is_ok() {
                break;
            }
        }
        let name = ServerName::try_from(host.to_owned());
        let name = name.map_err(|error| Problem::failed("the host's name")(error.into()))?;
        let secured = TlsConnector::from(Arc::clone(&self.client)).connect(name, stream?);
        let secured = timeout(PATIENCE, secured).await;
        let secured = secured.map_err(|_| Problem::Failed("the host does not answer".into()))?;
        let secured =
            secured.map_err(|error| Problem::failed("a secure connection")(error.into()))?;
        let broken = |error: hyper::Error| Problem::failed("the host")(error.into());
        let opened = hyper::client::conn::http1::handshake(TokioIo::new(secured)).await;
        let (mut sender, connection) = opened.map_err(broken)?;
        let connection = Task(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let request = Request::from_parts(parts, body);
        let answer = sender.send_request(request).await.map_err(broken)?;
        pass_back(answer, values, connection)
    }

    /// Puts the real keys into the headers. Returns the names of those that were used.
    fn fill_in(&self, host: &str, headers: &mut HeaderMap) -> Result<Vec<String>, Problem> {
        let mut used = Vec::new();
        for value in headers.values_mut() {
            let Ok(mut text) = value.to_str().map(str::to_owned) else {
                continue;
            };
            // User name and password travel in another form.
            let inner = text
                .split_once(' ')
                .filter(|(kind, _)| kind.eq_ignore_ascii_case("basic"))
                .and_then(|(_, coded)| BASE64_STANDARD.decode(coded.trim()).ok())
                .and_then(|plain| String::from_utf8(plain).ok());
            let is_coded = inner.is_some();
            let mut plain = inner.unwrap_or_else(|| text.clone());
            let before = used.len();
            for held in &self.held {
                if !plain.contains(&held.placeholder) {
                    continue;
                }
                if !held.hosts.contains(host) {
                    let name = &held.name;
                    return Err(Problem::Refused(format!(
                        "{name} is not meant for this host"
                    )));
                }
                plain = plain.replace(&held.placeholder, &held.value);
                used.push(held.name.clone());
            }
            if used.len() == before {
                continue;
            }
            text = match is_coded {
                true => format!("Basic {}", BASE64_STANDARD.encode(plain)),
                false => plain,
            };
            *value = HeaderValue::from_str(&text)
                .map_err(|_| Problem::refused("a header cannot be sent"))?;
            value.set_sensitive(true);
        }
        used.sort();
        used.dedup();
        Ok(used)
    }

    /// Writes a request to the audit log. Unless that worked, it must not be sent.
    async fn note(&self, mut request: Outbound) -> Result<(), String> {
        let too_many = || Err("the program made too many requests".into());
        let number = self.requests.fetch_add(1, Ordering::Relaxed);
        if number > REQUESTS {
            return too_many();
        }
        let is_last = number == REQUESTS;
        if is_last {
            request.refused = Some("there were too many requests; no more are recorded".into());
        }
        let record = Arc::clone(&self.record);
        // The database can keep a thread waiting.
        let written = spawn_blocking(move || record(&request)).await;
        let written = written.map_err(|error| error.to_string()).flatten();
        written.map_err(|error| format!("the audit log cannot be written: {error}"))?;
        if is_last { too_many() } else { Ok(()) }
    }

    async fn refuse(&self, method: &Method, host: &str, reason: &str) -> Answer {
        let refused = Outbound {
            method: method.as_str().chars().take(20).collect(),
            host: host.chars().take(253).collect(),
            secrets: Vec::new(),
            refused: Some(reason.into()),
        };
        // Nothing is sent either way.
        let _ = self.note(refused).await;
        say(StatusCode::FORBIDDEN, &format!("not allowed: {reason}"))
    }
}

/// Makes a certificate authority. Returns it with its certificate as PEM.
fn authority() -> Result<(Issuer<'static, KeyPair>, String), rcgen::Error> {
    let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut wanted = CertificateParams::new(Vec::new())?;
    let name = "Rizy, for one program";
    wanted.distinguished_name.push(DnType::CommonName, name);
    wanted.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    wanted.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let certificate = wanted.self_signed(&key)?.pem();
    Ok((Issuer::new(wanted, key), certificate))
}

fn server() -> hyper::server::conn::http1::Builder {
    let mut server = hyper::server::conn::http1::Builder::new();
    server
        .timer(TokioTimer::new())
        .header_read_timeout(PATIENCE);
    server
}

/// An answer from the gate itself.
fn say(status: StatusCode, text: &str) -> Answer {
    let text = match text {
        "" => String::new(),
        text => format!("rizy: {text}\n"),
    };
    let mut answer = Response::new(Either::Right(Full::from(text)));
    *answer.status_mut() = status;
    answer
}

/// A request can name its host in two places. Many hosts share one server, so a request through the
/// tunnel to one could be meant for another.
fn check_target(host: &str, uri: &Uri, headers: &HeaderMap) -> Result<(), &'static str> {
    let is_same = |name: &str| {
        let name = name.strip_suffix(":443").unwrap_or(name);
        name.eq_ignore_ascii_case(host)
    };
    let mut named = headers.get_all(header::HOST).iter();
    let (Some(first), None) = (named.next(), named.next()) else {
        return Err("it does not name one host");
    };
    let fits = first.to_str().is_ok_and(is_same)
        && uri.authority().is_none_or(|named| is_same(named.as_str()));
    fits.then_some(())
        .ok_or("it is meant for another host than its tunnel")
}

/// Removes the keys from an answer. A host may repeat what it was sent.
fn pass_back(
    answer: Response<Incoming>,
    values: Vec<Vec<u8>>,
    connection: Task,
) -> Result<Answer, Problem> {
    let (mut parts, inner) = answer.into_parts();
    if parts.status == StatusCode::SWITCHING_PROTOCOLS {
        return Err(Problem::Failed("the host changed the protocol".into()));
    }
    let coding = parts.headers.get(header::CONTENT_ENCODING);
    if !values.is_empty() && coding.is_some_and(|coding| coding != "identity") {
        let reason = "the host compressed its answer, so keys cannot be removed from it";
        return Err(Problem::Failed(reason.into()));
    }
    for name in NOT_PASSED_ON {
        parts.headers.remove(name);
    }
    parts.headers.remove(header::UPGRADE);
    for value in parts.headers.values_mut() {
        let mut bytes = value.as_bytes().to_vec();
        if mask(&mut bytes, &values) {
            *value = HeaderValue::from_bytes(&bytes)
                .map_err(|error| Problem::failed("the host's answer")(error.into()))?;
        }
    }
    let body = Masked {
        inner,
        values,
        held: Vec::new(),
        _connection: connection,
    };
    Ok(Response::from_parts(parts, Either::Left(body)))
}

/// Writes stars over every one of `values`, so that lengths stay as they were announced.
fn mask(text: &mut [u8], values: &[Vec<u8>]) -> bool {
    let mut found = false;
    for value in values {
        let mut from = 0;
        while let Some(at) = text[from..]
            .windows(value.len())
            .position(|part| part == value)
        {
            text[from + at..][..value.len()].fill(b'*');
            from += at + value.len();
            found = true;
        }
    }
    found
}

/// The body of an answer, without keys.
struct Masked {
    inner: Incoming,
    values: Vec<Vec<u8>>,
    /// The end of what has arrived, if a key could begin there.
    held: Vec<u8>,
    _connection: Task,
}

impl Body for Masked {
    type Data = Bytes;
    type Error = Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Error>>> {
        let this = self.get_mut();
        loop {
            let ready = match ready!(Pin::new(&mut this.inner).poll_frame(context)) {
                Some(Err(error)) => return Poll::Ready(Some(Err(error.into()))),
                Some(Ok(frame)) => {
                    // Headers at the end are rare. They are dropped, not searched.
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    this.held.extend(&data);
                    mask(&mut this.held, &this.values);
                    let keep = begun(&this.held, &this.values);
                    let rest = this.held.split_off(this.held.len() - keep);
                    std::mem::replace(&mut this.held, rest)
                }
                None if this.held.is_empty() => return Poll::Ready(None),
                None => std::mem::take(&mut this.held),
            };
            if !ready.is_empty() {
                return Poll::Ready(Some(Ok(Frame::data(ready.into()))));
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.held.is_empty() && self.inner.is_end_stream()
    }
}

/// How many bytes at the end of `text` could be the beginning of one of `values`.
fn begun(text: &[u8], values: &[Vec<u8>]) -> usize {
    let longest = |value: &Vec<u8>| {
        let most = text.len().min(value.len() - 1);
        (1..=most).rev().find(|n| text.ends_with(&value[..*n]))
    };
    values.iter().filter_map(longest).max().unwrap_or(0)
}

/// A task that ends when this is dropped.
pub(crate) struct Task(pub JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}
