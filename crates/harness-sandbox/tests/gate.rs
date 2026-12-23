//! What the network gate lets through (FR-6.6). `process.rs` tests it with a real sandbox.
#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(target_os = "linux")]

mod common;

use base64::{Engine, prelude::BASE64_STANDARD};
use common::{KEY, SETTINGS, VARIABLE, World};
use harness_sandbox::{Gate, Network, Recorder};
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName, pem::PemObject},
};
use std::sync::Arc;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

struct Program {
    gate: Arc<Gate>,
    address: std::net::SocketAddr,
}

impl Program {
    async fn new(world: &Arc<World>) -> Self {
        Self::with(&world.network(), world.recorder()).await
    }

    async fn with(network: &Network, recorder: Recorder) -> Self {
        let gate = Arc::new(Gate::new(network, recorder).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(Arc::clone(&gate).serve(listener));
        Self { gate, address }
    }

    fn placeholder(&self) -> String {
        let (name, placeholder) = self.gate.placeholders().next().unwrap();
        assert_eq!(name, VARIABLE);
        placeholder.into()
    }

    /// Sends something to the gate without a tunnel.
    async fn plain(&self, request: &str) -> String {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        answer
    }

    /// Sends a request through a tunnel. If the tunnel is refused, returns that answer.
    async fn send(&self, target: &str, request: &str) -> String {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let connect = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
        stream.write_all(connect.as_bytes()).await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(stream.read_u8().await.unwrap());
        }
        let head = String::from_utf8(head).unwrap();
        if !head.starts_with("HTTP/1.1 200") {
            return head;
        }
        let mut roots = RootCertStore::empty();
        let certificate = CertificateDer::from_pem_slice(self.gate.certificate().as_bytes());
        roots.add(certificate.unwrap()).unwrap();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let host = target.split(':').next().unwrap().to_owned();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config));
        let name = ServerName::try_from(host).unwrap();
        let mut stream = tls.connect(name, stream).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer).await;
        String::from_utf8(answer).unwrap()
    }
}

/// The body of an answer that came in parts, each after a line with its length.
fn joined(answer: &str) -> String {
    let (_, mut rest) = answer.split_once("\r\n\r\n").unwrap();
    let mut body = String::new();
    while let Some((length, after)) = rest.split_once("\r\n") {
        let length = usize::from_str_radix(length, 16).unwrap();
        body.push_str(&after[..length]);
        rest = after[length..].strip_prefix("\r\n").unwrap();
    }
    body
}

fn get(host: &str, path: &str, headers: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{headers}Connection: close\r\n\r\n")
}

#[tokio::test]
async fn a_request_to_an_allowed_domain_succeeds() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let request = get("open.example.com", "/data?x=1", "X-Mine: 1\r\n");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(
        answer.starts_with("HTTP/1.1 200") && answer.ends_with("hello"),
        "{answer}"
    );
    let received = world.received();
    assert!(
        received[0].starts_with("GET /data?x=1 HTTP/1.1\r\n"),
        "{received:?}"
    );
    assert!(
        received[0].to_lowercase().contains("x-mine: 1"),
        "{received:?}"
    );
    // A host that sends the program elsewhere does not get it there.
    let request = get("open.example.com", "/moved", "");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 302"), "{answer}");
    assert_eq!(world.received().len(), 2);
}

#[tokio::test]
async fn a_request_to_any_other_domain_is_blocked() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    for target in [
        "evil.example.com:443",
        "example.com:443",
        "api.example.com.evil.com:443",
        "xapi.example.com:443",
        "api.example.com:22",
        "api.example.com.:443",
        "[::1]:443",
    ] {
        let answer = program.send(target, "").await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{target}: {answer}");
    }
    let plain = program
        .plain(&get("api.example.com", "http://api.example.com/", ""))
        .await;
    assert!(plain.starts_with("HTTP/1.1 403"), "{plain}");
    assert!(world.connected.lock().unwrap().is_empty());
    let noted = world.noted();
    assert_eq!(noted.len(), 8);
    assert!(noted.iter().all(|request| request.refused.is_some()));
    assert_eq!(noted[0].host, "evil.example.com");
}

/// Many hosts share a server, which goes by the name inside the tunnel.
#[tokio::test]
async fn a_request_cannot_be_meant_for_another_host_than_its_tunnel() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let (target, own) = ("open.example.com:443", "Host: open.example.com\r\n");
    let end = "Connection: close\r\n\r\n";
    for request in [
        get("evil.example.com", "/", ""),
        get("api.example.com", "/", ""),
        get("open.example.com", "https://evil.example.com/", ""),
        get("open.example.com", "/", "Host: evil.example.com\r\n"),
        format!("GET / HTTP/1.1\r\n{end}"),
        format!("CONNECT evil.example.com:443 HTTP/1.1\r\n{own}{end}"),
        format!("TRACE / HTTP/1.1\r\n{own}{end}"),
        get("open.example.com", "/", "Upgrade: websocket\r\n"),
    ] {
        let answer = program.send(target, &request).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{request}: {answer}");
    }
    assert!(world.received().is_empty());
    assert_eq!(world.noted().len(), 8);
}

#[tokio::test]
async fn a_request_to_the_cloud_metadata_address_is_blocked() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let answer = program.send("169.254.169.254:443", "").await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    let request = get(
        "169.254.169.254",
        "http://169.254.169.254/latest/meta-data/",
        "",
    );
    let answer = program.plain(&request).await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    // An allowed name can lead there too, alone or beside a good address.
    for address in [
        "169.254.169.254",
        "93.184.215.14 169.254.169.254",
        "127.0.0.1",
        "::ffff:10.0.0.1",
    ] {
        *world.addresses.lock().unwrap() = vec![address];
        let request = get("open.example.com", "/", "");
        let answer = program.send("open.example.com:443", &request).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{address}: {answer}");
    }
    assert!(world.connected.lock().unwrap().is_empty());
    assert_eq!(world.noted().len(), 6);
}

#[tokio::test]
async fn the_address_that_was_checked_is_the_one_that_is_used() {
    let world = World::new().await;
    *world.addresses.lock().unwrap() = vec!["93.184.215.14", "169.254.169.254"];
    let program = Program::new(&world).await;
    let request = get("open.example.com", "/", "");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    let connected = world.connected.lock().unwrap().clone();
    assert_eq!(connected, ["93.184.215.14:443".parse().unwrap()]);
}

#[tokio::test]
async fn a_placeholder_becomes_the_key_only_at_its_own_domain() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let placeholder = program.placeholder();
    assert!(!placeholder.contains(KEY));
    let bearer = format!("Authorization: Bearer {placeholder}\r\n");
    let coded = BASE64_STANDARD.encode(format!("user:{placeholder}"));
    let basic = format!("Authorization: Basic {coded}\r\n");
    let expected = BASE64_STANDARD.encode(format!("user:{KEY}"));
    for (header, expected) in [
        (&bearer, format!("Bearer {KEY}\r\n")),
        (&basic, format!("Basic {expected}\r\n")),
    ] {
        let request = get("api.example.com", "/", header);
        let answer = program.send("api.example.com:443", &request).await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        let received = world.received().pop().unwrap();
        assert!(received.contains(&expected), "{received}");
        assert_eq!(world.noted().pop().unwrap().secrets, [VARIABLE]);
    }
    // Not at another allowed host, and not in an address, which servers write into their logs.
    let count = world.received().len();
    for header in [&bearer, &basic] {
        let request = get("open.example.com", "/", header);
        let answer = program.send("open.example.com:443", &request).await;
        assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    }
    let request = get("api.example.com", &format!("/?key={placeholder}"), "");
    let answer = program.send("api.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 403"), "{answer}");
    assert_eq!(world.received().len(), count);
    let noted = format!("{:?}", world.noted());
    assert!(
        !noted.contains(KEY) && !noted.contains(&placeholder),
        "{noted}"
    );
}

#[tokio::test]
async fn a_key_that_the_host_repeats_does_not_reach_the_program() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let header = "Accept-Encoding: gzip\r\n";
    let request = get("api.example.com", "/echo", header);
    let answer = program.send("api.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert!(!answer.contains(KEY), "{answer}");
    let stars = "*".repeat(KEY.len());
    assert!(
        answer
            .to_lowercase()
            .contains(&format!("x-echo: got {stars}\r\n")),
        "{answer}"
    );
    // It came in two parts. What only begins like the key is still complete.
    let expected = format!("got {stars} and harness");
    assert_eq!(joined(&answer), expected, "{answer}");
    let received = world.received().pop().unwrap().to_lowercase();
    assert!(received.contains("accept-encoding: identity"), "{received}");
    let request = get("api.example.com", "/packed", "");
    let answer = program.send("api.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
}

#[tokio::test]
async fn a_request_that_cannot_be_recorded_is_not_sent() {
    let world = World::new().await;
    let full: Recorder = Arc::new(|_| Err("the disk is full".into()));
    let program = Program::with(&world.network(), full).await;
    let request = get("open.example.com", "/", "");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
    assert!(answer.contains("the disk is full"), "{answer}");
    assert!(world.connected.lock().unwrap().is_empty());
}

/// A program could otherwise fill the disk with the log of its attempts.
#[tokio::test]
async fn a_program_cannot_flood_the_audit_log() {
    let world = World::new().await;
    let program = Program::new(&world).await;
    let stream = TcpStream::connect(program.address).await.unwrap();
    let (mut answers, mut requests) = stream.into_split();
    let ask = async {
        let request = "GET http://x.test/ HTTP/1.1\r\nHost: x.test\r\n\r\n".repeat(100);
        for _ in 0..101 {
            requests.write_all(request.as_bytes()).await.unwrap();
        }
        requests.shutdown().await.unwrap();
    };
    let mut said = Vec::new();
    let _ = tokio::join!(ask, answers.read_to_end(&mut said));
    assert_eq!(world.noted().len(), 10_001);
    let request = get("open.example.com", "/", "");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
    assert_eq!((world.noted().len(), world.received().len()), (10_001, 0));
}

/// Otherwise anyone between here and the host could read the keys.
#[tokio::test]
async fn a_host_must_prove_who_it_is() {
    let (world, stranger) = (World::new().await, World::new().await);
    struct Mixed(Arc<World>, Arc<World>);
    impl harness_sandbox::Outside for Mixed {
        fn look_up<'a>(
            &'a self,
            host: &'a str,
        ) -> harness_sandbox::BoxFuture<'a, std::io::Result<Vec<std::net::IpAddr>>> {
            self.0.look_up(host)
        }
        fn connect(
            &self,
            address: std::net::SocketAddr,
        ) -> harness_sandbox::BoxFuture<'_, std::io::Result<TcpStream>> {
            self.1.connect(address)
        }
        fn authorities(&self) -> Vec<Vec<u8>> {
            self.0.authorities()
        }
    }
    let network = Network::load(SETTINGS, "").unwrap();
    let network = network.with_outside(Arc::new(Mixed(world, Arc::clone(&stranger))));
    let program = Program::with(&network, stranger.recorder()).await;
    let request = get("open.example.com", "/", "");
    let answer = program.send("open.example.com:443", &request).await;
    assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
    assert!(stranger.received().is_empty());
}

#[tokio::test]
async fn placeholders_and_authorities_are_new_for_each_program() {
    let world = World::new().await;
    let (one, other) = (Program::new(&world).await, Program::new(&world).await);
    assert_ne!(one.placeholder(), other.placeholder());
    assert_ne!(one.gate.certificate(), other.gate.certificate());
    assert!(!one.gate.certificate().contains("PRIVATE"));
}

#[test]
fn nothing_can_be_reached_by_default() {
    for settings in ["", "[sandbox]\n", "[sandbox.network]\nhosts = []\n"] {
        assert!(!Network::load(settings, "").unwrap().is_open());
    }
    assert!(Network::load(SETTINGS, "").unwrap().is_open());
}

#[test]
fn a_project_cannot_open_the_network() {
    let error = Network::load("", SETTINGS).unwrap_err().to_string();
    assert!(error.contains("sandbox.network"), "{error}");
}

#[test]
fn mistakes_in_the_settings_are_reported() {
    let hosts = |hosts: &str| format!("[sandbox.network]\nhosts = [{hosts}]\n");
    for host in [
        "*",
        "*.example.com",
        "localhost",
        "10.0.0.1",
        "[::1]",
        "https://example.com",
        "example.com:80",
        "Example.com",
        "example.com.",
        "a..b",
        "",
    ] {
        let found = Network::load(&hosts(&format!("{host:?}")), "");
        assert!(found.is_err(), "{host}");
    }
    let secret = |variable: &str, own: &str| {
        let start = hosts("\"example.com\"");
        format!("{start}[[sandbox.network.secret]]\nvariable = {variable:?}\nhosts = [{own}]\n")
    };
    assert!(Network::load(&secret("KEY", "\"example.com\""), "").is_ok());
    for wrong in [
        secret("KEY", ""),
        secret("KEY", "\"other.com\""),
        secret("PATH", "\"example.com\""),
    ] {
        assert!(Network::load(&wrong, "").is_err(), "{wrong}");
    }
}

/// The list may stay in the settings while credentials are turned off.
#[test]
fn a_variable_is_a_placeholder_or_a_real_credential_but_not_both() {
    for (switch, is_fine) in [
        ("credentials = true", false),
        ("credentials = false", true),
        ("", true),
    ] {
        let start = format!("[sandbox]\n{switch}\ncredential_variables = [\"{VARIABLE}\"]\n");
        let settings = SETTINGS.replace("[sandbox.network]", &format!("{start}[sandbox.network]"));
        let found = Network::load(&settings, "");
        assert_eq!(found.is_ok(), is_fine, "{switch}: {found:?}");
    }
}

#[test]
fn a_key_that_is_listed_but_not_set_is_reported() {
    let settings = SETTINGS.replace(VARIABLE, "RIZY_NOT_SET");
    let network = Network::load(&settings, "").unwrap();
    let error = Gate::new(&network, Arc::new(|_| Ok(()))).err().unwrap();
    assert!(error.contains("RIZY_NOT_SET"), "{error}");
}
