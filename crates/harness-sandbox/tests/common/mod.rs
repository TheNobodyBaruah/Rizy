//! An internet that is only this process: one HTTPS server that plays every host.
#![allow(dead_code, reason = "not every test program needs everything")]

use harness_sandbox::{BoxFuture, Network, Outbound, Outside, Recorder};
use rcgen::{CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::{ServerConfig, pki_types::PrivatePkcs8KeyDer};
use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// Tests cannot set variables, but cargo sets this one.
pub const VARIABLE: &str = "CARGO_PKG_NAME";
pub const KEY: &str = env!("CARGO_PKG_NAME");

/// Allows `api.example.com`, where the key belongs, and `open.example.com`.
pub const SETTINGS: &str = r#"
[sandbox.network]
hosts = ["api.example.com", "open.example.com"]
[[sandbox.network.secret]]
variable = "CARGO_PKG_NAME"
hosts = ["api.example.com"]
"#;

pub struct World {
    server: SocketAddr,
    authority: Vec<u8>,
    /// What each look-up gives. The last one is repeated.
    pub addresses: Mutex<Vec<&'static str>>,
    look_ups: AtomicUsize,
    /// Every address that was connected to.
    pub connected: Mutex<Vec<SocketAddr>>,
    /// Every request that arrived.
    pub received: Arc<Mutex<Vec<String>>>,
    /// Everything for the audit log.
    pub noted: Mutex<Vec<Outbound>>,
}

impl World {
    pub async fn new() -> Arc<Self> {
        let key = KeyPair::generate().unwrap();
        let mut wanted = CertificateParams::new(Vec::new()).unwrap();
        wanted.distinguished_name.push(DnType::CommonName, "World");
        wanted.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let authority = wanted.self_signed(&key).unwrap().der().to_vec();
        let issuer = Issuer::new(wanted, key);
        let key = KeyPair::generate().unwrap();
        let names = ["api", "open", "evil"].map(|name| format!("{name}.example.com"));
        let wanted = CertificateParams::new(names.to_vec()).unwrap();
        let own = wanted.signed_by(&key, &issuer).unwrap().der().clone();
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![own],
                PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let received = Arc::new(Mutex::new(Vec::new()));
        let world = Arc::new(Self {
            server: listener.local_addr().unwrap(),
            authority,
            addresses: Mutex::new(vec!["93.184.215.14"]),
            look_ups: AtomicUsize::new(0),
            connected: Mutex::default(),
            received: Arc::clone(&received),
            noted: Mutex::default(),
        });
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (tls, received) = (tls.clone(), Arc::clone(&received));
                tokio::spawn(async move {
                    if let Ok(stream) = tls.accept(stream).await {
                        let _ = answer(stream, &received).await;
                    }
                });
            }
        });
        world
    }

    pub fn network(self: &Arc<Self>) -> Network {
        let network = Network::load(SETTINGS, "").unwrap();
        network.with_outside(Arc::clone(self) as Arc<dyn Outside>)
    }

    pub fn recorder(self: &Arc<Self>) -> Recorder {
        let world = Arc::clone(self);
        Arc::new(move |request| {
            // Whether it was written down before it was sent.
            let arrived = world.received.lock().unwrap().len();
            let mut noted = world.noted.lock().unwrap();
            let sent = noted.iter().filter(|r| r.refused.is_none()).count();
            assert_eq!(arrived, sent, "a request was sent before it was recorded");
            noted.push(request.clone());
            Ok(())
        })
    }

    pub fn noted(&self) -> Vec<Outbound> {
        self.noted.lock().unwrap().clone()
    }

    pub fn received(&self) -> Vec<String> {
        self.received.lock().unwrap().clone()
    }
}

impl Outside for World {
    fn look_up<'a>(&'a self, _: &'a str) -> BoxFuture<'a, io::Result<Vec<IpAddr>>> {
        let turn = self.look_ups.fetch_add(1, Ordering::SeqCst);
        let addresses = self.addresses.lock().unwrap();
        let found = addresses[turn.min(addresses.len() - 1)];
        let found = found.split(' ').map(|one| one.parse().unwrap()).collect();
        Box::pin(async { Ok(found) })
    }

    fn connect(&self, address: SocketAddr) -> BoxFuture<'_, io::Result<TcpStream>> {
        self.connected.lock().unwrap().push(address);
        Box::pin(TcpStream::connect(self.server))
    }

    fn authorities(&self) -> Vec<Vec<u8>> {
        vec![self.authority.clone()]
    }
}

/// Answers one request, depending on its path.
async fn answer(
    mut stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    received: &Mutex<Vec<String>>,
) -> io::Result<()> {
    let mut request = Vec::new();
    while !request.ends_with(b"\r\n\r\n") {
        request.push(stream.read_u8().await?);
    }
    let request = String::from_utf8(request).unwrap();
    received.lock().unwrap().push(request.clone());
    let path = request.split(' ').nth(1).unwrap_or_default();
    if path == "/echo" {
        let (start, end) = KEY.split_at(5);
        let head = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n";
        let head = format!("{head}X-Echo: got {KEY}\r\nConnection: close\r\n\r\n");
        stream.write_all(head.as_bytes()).await?;
        for part in ["got ", start, end, " and harness"] {
            let chunk = format!("{:x}\r\n{part}\r\n", part.len());
            stream.write_all(chunk.as_bytes()).await?;
            stream.flush().await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stream.write_all(b"0\r\n\r\n").await?;
    } else {
        let more = match path {
            "/packed" => "Content-Encoding: gzip\r\n",
            "/moved" => "Location: https://evil.example.com/\r\n",
            _ => "",
        };
        let status = if path == "/moved" {
            "302 Found"
        } else {
            "200 OK"
        };
        let length = "Content-Length: 5\r\nConnection: close\r\n";
        let whole = format!("HTTP/1.1 {status}\r\n{more}{length}\r\nhello");
        stream.write_all(whole.as_bytes()).await?;
    }
    stream.shutdown().await
}
