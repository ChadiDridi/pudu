//! TLS for both sides of a connection, and the HTTP client for talking to other systems.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{anyhow, bail, Context, Result};
use parking_lot::Mutex;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::{ClientHello, ResolvesServerCert, WebPkiClientVerifier};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection, StreamOwned};

fn provider() -> Arc<CryptoProvider> {
    static P: std::sync::OnceLock<Arc<CryptoProvider>> = std::sync::OnceLock::new();
    // It lacks post-quantum key exchange, hence the warning. The alternative needs a C toolchain
    // for every target and makes the binary a good deal larger.
    #[allow(deprecated)]
    P.get_or_init(|| Arc::new(rustls::crypto::ring::default_provider())).clone()
}

fn certs(p: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let l: Vec<_> = CertificateDer::pem_file_iter(p)
        .and_then(Iterator::collect)
        .map_err(|e| anyhow!("{}: {e}", p.display()))?;
    if l.is_empty() {
        bail!("{}: no certificate in it", p.display());
    }
    Ok(l)
}

fn key(p: &Path) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_file(p).map_err(|e| anyhow!("{}: no usable private key: {e}", p.display()))
}

fn roots(ca: &Path) -> Result<RootCertStore> {
    let mut r = RootCertStore::empty();
    for c in certs(ca)? {
        r.add(c).with_context(|| ca.display().to_string())?;
    }
    Ok(r)
}

/// The certificate of a server, read again when the files change: renewing one needs no restart.
struct Certs {
    cert: PathBuf,
    key: PathBuf,
    state: Mutex<(Instant, Option<SystemTime>, Arc<CertifiedKey>)>,
}

impl std::fmt::Debug for Certs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Certs({})", self.cert.display())
    }
}

impl Certs {
    fn load(cert: &Path, k: &Path) -> Result<Arc<CertifiedKey>> {
        let c = CertifiedKey::from_der(certs(cert)?, key(k)?, &provider())
            .with_context(|| format!("{} and {}", cert.display(), k.display()))?;
        Ok(Arc::new(c))
    }

    fn changed(&self) -> Option<SystemTime> {
        let t = |p: &Path| p.metadata().and_then(|m| m.modified()).ok();
        t(&self.cert).max(t(&self.key))
    }
}

impl ResolvesServerCert for Certs {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let mut s = self.state.lock();
        if s.0.elapsed() > Duration::from_secs(10) {
            s.0 = Instant::now();
            let now = self.changed();
            if now != s.1 {
                match Certs::load(&self.cert, &self.key) {
                    Ok(c) => (s.1, s.2) = (now, c),
                    // Half of a renewal may be done: the old one is good until the next look.
                    Err(e) => eprintln!("error: TLS certificate not reloaded: {e:#}"),
                }
            }
        }
        Some(s.2.clone())
    }
}

/// `client_ca`: clients have to show a certificate signed by it.
pub fn server_config(cert: &Path, key: &Path, client_ca: Option<&Path>) -> Result<Arc<ServerConfig>> {
    let b = ServerConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?;
    let b = match client_ca {
        Some(ca) => {
            let v = WebPkiClientVerifier::builder_with_provider(Arc::new(roots(ca)?), provider());
            b.with_client_cert_verifier(v.build().with_context(|| ca.display().to_string())?)
        }
        None => b.with_no_client_auth(),
    };
    let c = Certs {
        cert: cert.to_path_buf(),
        key: key.to_path_buf(),
        state: Mutex::new((Instant::now(), None, Certs::load(cert, key)?)),
    };
    c.state.lock().1 = c.changed();
    let mut cfg = b.with_cert_resolver(Arc::new(c));
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

/// How to check the server at the other end.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClientTls {
    /// Trust only this authority, instead of the public ones.
    pub ca: Option<PathBuf>,
    /// Take any certificate.
    pub insecure: bool,
    /// Certificate and key to show.
    pub identity: Option<(PathBuf, PathBuf)>,
}

#[derive(Debug)]
struct NoCheck(Arc<CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for NoCheck {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

impl ClientTls {
    fn config(&self) -> Result<Arc<ClientConfig>> {
        let b = ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions()?;
        let b = if self.insecure {
            b.dangerous().with_custom_certificate_verifier(Arc::new(NoCheck(provider())))
        } else {
            let r = match &self.ca {
                Some(ca) => roots(ca)?,
                None => RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() },
            };
            b.with_root_certificates(r)
        };
        Ok(Arc::new(match &self.identity {
            Some((c, k)) => b.with_client_auth_cert(certs(c)?, key(k)?)?,
            None => b.with_no_client_auth(),
        }))
    }

    /// Fails early when a file is missing or wrong.
    pub fn check(&self) -> Result<()> {
        self.config().map(|_| ())
    }

    /// Continues a connection with TLS.
    pub fn wrap(&self, host: &str, s: TcpStream) -> Result<Conn> {
        let name = ServerName::try_from(host.to_string()).with_context(|| format!("bad host name {host}"))?;
        let c = ClientConnection::new(self.config()?, name)?;
        let mut s = StreamOwned::new(c, s);
        // Certificate errors should show up here and not at some later write.
        while s.conn.is_handshaking() {
            s.conn.complete_io(&mut s.sock).with_context(|| format!("TLS with {host}"))?;
        }
        Ok(Conn::Client(Box::new(s)))
    }
}

/// A blocking connection, with or without TLS.
pub enum Conn {
    Plain(TcpStream),
    Client(Box<StreamOwned<ClientConnection, TcpStream>>),
    Server(Box<StreamOwned<ServerConnection, TcpStream>>),
}

pub const TIMEOUT: Duration = Duration::from_secs(20);

/// Connects to the first address of `host:port` that answers.
pub fn dial(host: &str, port: u16) -> Result<TcpStream> {
    let bare = host.trim_matches(['[', ']']);
    let all: Vec<SocketAddr> =
        (bare, port).to_socket_addrs().with_context(|| format!("cannot resolve {host}"))?.collect();
    let mut last = anyhow!("no address for {host}");
    for a in all {
        match TcpStream::connect_timeout(&a, Duration::from_secs(5)) {
            Ok(s) => {
                s.set_read_timeout(Some(TIMEOUT))?;
                s.set_write_timeout(Some(TIMEOUT))?;
                s.set_nodelay(true)?;
                return Ok(s);
            }
            Err(e) => last = anyhow!("cannot connect to {a}: {e}"),
        }
    }
    Err(last)
}

impl Conn {
    pub fn connect(host: &str, port: u16, tls: Option<&ClientTls>) -> Result<Conn> {
        let s = dial(host, port)?;
        match tls {
            Some(t) => t.wrap(host.trim_matches(['[', ']']), s),
            None => Ok(Conn::Plain(s)),
        }
    }

    /// The server side of a connection just accepted.
    pub fn accept(s: TcpStream, tls: Option<&Arc<ServerConfig>>) -> Result<Conn> {
        Ok(match tls {
            Some(c) => Conn::Server(Box::new(StreamOwned::new(ServerConnection::new(c.clone())?, s))),
            None => Conn::Plain(s),
        })
    }

    pub fn tcp(&self) -> &TcpStream {
        match self {
            Conn::Plain(s) => s,
            Conn::Client(s) => &s.sock,
            Conn::Server(s) => &s.sock,
        }
    }
}

impl Read for Conn {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let r = match self {
            Conn::Plain(s) => return s.read(b),
            Conn::Client(s) => s.read(b),
            Conn::Server(s) => s.read(b),
        };
        match r {
            // Many programs hang up without saying goodbye.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Ok(0),
            r => r,
        }
    }
}

impl Write for Conn {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(b),
            Conn::Client(s) => s.write(b),
            Conn::Server(s) => s.write(b),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Client(s) => s.flush(),
            Conn::Server(s) => s.flush(),
        }
    }
}

/// An HTTP client that keeps its connections.
#[derive(Clone)]
pub struct Http {
    agent: ureq::Agent,
}

pub struct Answer {
    pub status: u16,
    pub headers: ureq::http::HeaderMap,
    pub body: Vec<u8>,
}

impl Http {
    pub fn new(tls: &ClientTls, timeout: Duration) -> Result<Http> {
        Http::keeping(2, tls, timeout)
    }

    /// Goes where it is sent. The login is not told to other servers.
    pub fn following(redirects: u32, tls: &ClientTls, timeout: Duration) -> Result<Http> {
        Http::build(2, redirects, tls, timeout)
    }

    /// Keeps up to `idle` unused connections to each server.
    pub fn keeping(idle: usize, tls: &ClientTls, timeout: Duration) -> Result<Http> {
        Http::build(idle, 0, tls, timeout)
    }

    fn build(idle: usize, redirects: u32, tls: &ClientTls, timeout: Duration) -> Result<Http> {
        use ureq::tls::{Certificate, ClientCert, PrivateKey, RootCerts, TlsConfig};
        tls.check()?;
        let mut t = TlsConfig::builder()
            .unversioned_rustls_crypto_provider(provider())
            .disable_verification(tls.insecure)
            .root_certs(RootCerts::WebPki);
        let list = |p: &Path| -> Result<Vec<Certificate<'static>>> {
            Ok(certs(p)?.iter().map(|c| Certificate::from_der(c.as_ref()).to_owned()).collect())
        };
        if let Some(ca) = &tls.ca {
            t = t.root_certs(RootCerts::new_with_certs(&list(ca)?));
        }
        if let Some((c, k)) = &tls.identity {
            let k = PrivateKey::from_pem(&std::fs::read(k)?)?;
            t = t.client_cert(Some(ClientCert::new_with_certs(&list(c)?, k)));
        }
        let agent = ureq::Agent::config_builder()
            .tls_config(t.build())
            .timeout_global(Some(timeout))
            .timeout_connect(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .max_redirects(redirects)
            .max_redirects_will_error(false)
            .max_idle_connections(2 * idle)
            .max_idle_connections_per_host(idle)
            .user_agent(concat!("pudu/", env!("CARGO_PKG_VERSION")))
            .proxy(None)
            .build()
            .new_agent();
        Ok(Http { agent })
    }

    pub fn send(&self, method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Answer> {
        let mut r = ureq::http::Request::builder().method(method).uri(url);
        for (k, v) in headers {
            r = r.header(*k, *v);
        }
        let sent = if body.is_empty() && matches!(method, "GET" | "HEAD" | "DELETE") {
            self.agent.run(r.body(())?)
        } else {
            self.agent.run(r.body(body)?)
        };
        let mut a = sent.with_context(|| format!("{method} {url}"))?;
        let status = a.status().as_u16();
        let headers = std::mem::take(a.headers_mut());
        let mut body = Vec::new();
        // These have none, even if they say how it is compressed.
        if method != "HEAD" && !matches!(status, 204 | 304) {
            let mut r = a.body_mut().with_config().limit(1 << 30).reader();
            match r.read_to_end(&mut body).map_err(ureq::Error::from) {
                Err(ureq::Error::Decompress(_, e))
                    if body.is_empty() && e.kind() == std::io::ErrorKind::UnexpectedEof => {}
                r => drop(r.with_context(|| format!("{method} {url}"))?),
            }
        }
        Ok(Answer { status, headers, body })
    }

    /// Sends JSON, and fails unless the status is a good one.
    pub fn json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, &str)],
        v: &serde_json::Value,
    ) -> Result<Answer> {
        let mut h = vec![("content-type", "application/json")];
        h.extend(headers);
        let a = self.send(method, url, &h, v.to_string().as_bytes())?;
        if !(200..300).contains(&a.status) {
            let text = String::from_utf8_lossy(&a.body);
            bail!("{method} {url}: status {}: {}", a.status, text.chars().take(300).collect::<String>());
        }
        Ok(a)
    }
}

/// Whether a request surely never arrived.
pub fn never_sent(e: &anyhow::Error) -> bool {
    use ureq::{Error, Timeout};
    e.downcast_ref::<Error>().is_some_and(|e| match e {
        Error::Io(e) => e.kind() == std::io::ErrorKind::ConnectionRefused,
        Error::HostNotFound | Error::ConnectionFailed => true,
        Error::Timeout(t) => matches!(t, Timeout::Connect | Timeout::Resolve),
        _ => false,
    })
}

pub fn basic(user: &str, password: &str) -> String {
    use base64::Engine as _;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
}

/// Accepts TLS connections for axum. Handshakes happen beside each other, so that a slow
/// client does not hold up the rest.
pub struct TlsListener {
    rx: tokio::sync::mpsc::Receiver<(tokio_rustls::server::TlsStream<tokio::net::TcpStream>, SocketAddr)>,
    addr: SocketAddr,
}

impl TlsListener {
    pub fn new(l: tokio::net::TcpListener, cfg: Arc<ServerConfig>) -> std::io::Result<TlsListener> {
        let addr = l.local_addr()?;
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        let acceptor = tokio_rustls::TlsAcceptor::from(cfg);
        let room = Arc::new(tokio::sync::Semaphore::new(64));
        tokio::spawn(async move {
            while let Ok(permit) = room.clone().acquire_owned().await {
                let conn = tokio::select! {
                    c = l.accept() => c,
                    () = tx.closed() => return,
                };
                let Ok((s, peer)) = conn else {
                    // Out of file descriptors, most likely.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                };
                let (tx, acceptor) = (tx.clone(), acceptor.clone());
                tokio::spawn(async move {
                    let done = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(s)).await;
                    drop(permit);
                    if let Ok(Ok(s)) = done {
                        let _ = tx.send((s, peer)).await;
                    }
                });
            }
        });
        Ok(TlsListener { rx, addr })
    }
}

/// Who is at the other end of a connection to this server.
#[derive(Clone, Copy, Debug)]
pub struct Peer(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, tokio::net::TcpListener>>
    for Peer
{
    fn connect_info(s: axum::serve::IncomingStream<'_, tokio::net::TcpListener>) -> Peer {
        Peer(*s.remote_addr())
    }
}

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, TlsListener>> for Peer {
    fn connect_info(s: axum::serve::IncomingStream<'_, TlsListener>) -> Peer {
        Peer(*s.remote_addr())
    }
}

impl axum::serve::Listener for TlsListener {
    type Io = tokio_rustls::server::TlsStream<tokio::net::TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, SocketAddr) {
        match self.rx.recv().await {
            Some(c) => c,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> std::io::Result<SocketAddr> {
        Ok(self.addr)
    }
}
