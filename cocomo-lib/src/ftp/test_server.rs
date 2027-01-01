// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Minimal in-process explicit-FTPS server for [`super::FtpFs`] tests.
//!
//! Speaks the command subset the FTP client sends during an FTPS session
//! (`AUTH TLS`, `PBSZ 0`, `PROT P`, TLS-required `USER`/`PASS`, `TYPE`,
//! `PWD`, `CWD`, `SIZE`, `MDTM`, `NLST`, `PASV`, `RETR`, `STOR`, `QUIT`).
//! It records every command and every data-connection handshake so tests can
//! assert that the data channel is protected.
//!
//! Two modes cover the two sides of the protection check:
//!
//! - [`ServerMode::Strict`] rejects data commands until `PROT P` was accepted
//!   and requires TLS on every data connection.
//! - [`ServerMode::PlaintextTrap`] acknowledges `PROT P` but speaks plaintext
//!   on the data connection, recording any raw bytes the client sends so a
//!   regression to an unprotected data channel is caught.

use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::Arc,
    time::Duration,
};

use parking_lot::Mutex;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose,
    IsCa, Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use tokio::{
    io::{
        AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader,
    },
    net::{TcpListener, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        ServerConfig,
        pki_types::{CertificateDer, PrivateKeyDer},
    },
};

use super::FtpConfig;

/// Timeout for every await that must complete during a test.
const TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Idle timeout used when the trap server harvests raw bytes from a data
/// connection that may be waiting for a TLS handshake reply.
const TRAP_IDLE_TIMEOUT: Duration = Duration::from_millis(200);

/// Mode controlling how the test server treats data-channel protection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ServerMode {
    /// Reject data commands until `PROT P` was accepted and require TLS on
    /// every data connection.
    Strict,
    /// Acknowledge `PROT P` but speak plaintext on data connections and
    /// record any raw payload bytes sent by the client.
    PlaintextTrap,
}

/// Recorded outcome of a data-connection handshake attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DataHandshake {
    /// `true` if the data connection completed a TLS handshake.
    pub(crate) tls: bool,
}

/// State shared by the accept loop and all control connections.
struct Shared {
    mode: ServerMode,
    fs: Mutex<FsState>,
    commands: Mutex<Vec<String>>,
    handshakes: Mutex<Vec<DataHandshake>>,
    plaintext_payload: Mutex<Vec<u8>>,
}

/// In-memory files and directories served by the test server.
struct FsState {
    files: HashMap<String, Vec<u8>>,
    dirs: HashSet<String>,
}

/// A minimal explicit-FTPS server listening on an ephemeral loopback port.
pub(crate) struct LocalFtpsServer {
    port: u16,
    ca_der: Vec<u8>,
    shared: Arc<Shared>,
}

impl LocalFtpsServer {
    /// Start a server in `mode` with a freshly generated certificate signed
    /// by a freshly generated test CA.
    pub(crate) async fn start(mode: ServerMode) -> Self {
        let certs = generate_test_certificates();
        let acceptor = server_tls_acceptor(&certs);
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind test FTPS server");
        let port = listener.local_addr().expect("local addr").port();
        let shared = Arc::new(Shared {
            mode,
            fs: Mutex::new(FsState {
                files: HashMap::new(),
                dirs: HashSet::from(["/".to_string()]),
            }),
            commands: Mutex::new(Vec::new()),
            handshakes: Mutex::new(Vec::new()),
            plaintext_payload: Mutex::new(Vec::new()),
        });
        let accept_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            loop {
                let Ok((control, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                let shared = Arc::clone(&accept_shared);
                tokio::spawn(async move {
                    ControlSession {
                        reader: Some(BufReader::new(box_stream(control))),
                        acceptor,
                        shared,
                        tls_active: false,
                        prot_p: false,
                        cwd: "/".to_string(),
                        pending_data: None,
                        restart_offset: 0,
                    }
                    .run()
                    .await;
                });
            }
        });
        Self {
            port,
            ca_der: certs.ca_der,
            shared,
        }
    }

    /// Client configuration pointing at this server with `tls` enabled.
    pub(crate) fn config(&self) -> FtpConfig {
        FtpConfig {
            // Use the DNS name covered by the generated server certificate.
            host: "localhost".into(),
            port: self.port,
            username: "user".into(),
            password: "pass".into(),
            tls: true,
            root_path: None,
        }
    }

    /// DER-encoded CA certificate that signed this server's certificate.
    pub(crate) fn ca_der(&self) -> &[u8] {
        &self.ca_der
    }

    /// Seed a file so a read can transfer content without a prior write.
    pub(crate) fn seed_file(&self, path: &str, content: Vec<u8>) {
        let path = resolve_path("/", path);
        insert_file(&self.shared, &path, content);
    }

    /// Commands recorded so far, in arrival order.
    pub(crate) fn commands(&self) -> Vec<String> {
        self.shared.commands.lock().clone()
    }

    /// Data-connection handshake outcomes recorded so far.
    pub(crate) fn data_handshakes(&self) -> Vec<DataHandshake> {
        self.shared.handshakes.lock().clone()
    }

    /// Raw bytes received on data connections in trap mode.
    pub(crate) fn plaintext_payload(&self) -> Vec<u8> {
        self.shared.plaintext_payload.lock().clone()
    }
}

// ---------------------------------------------------------------------------
// Certificate generation
// ---------------------------------------------------------------------------

/// Generated test CA and server certificate/key in DER form.
struct TestCertificates {
    ca_der: Vec<u8>,
    server_der: Vec<u8>,
    server_key_der: Vec<u8>,
}

/// Generate a test CA and a server certificate for `127.0.0.1` and
/// `localhost` signed by it.
fn generate_test_certificates() -> TestCertificates {
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .expect("failed to generate test CA key");
    let mut ca_params =
        CertificateParams::new(Vec::<String>::new()).expect("CA params");
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "cocomo test CA");
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
        KeyUsagePurpose::CrlSign,
    ];
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .expect("failed to self-sign test CA");

    let server_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
        .expect("failed to generate test server key");
    let mut server_params = CertificateParams::new(vec![
        "127.0.0.1".to_string(),
        "localhost".to_string(),
    ])
    .expect("server params");
    server_params
        .distinguished_name
        .push(DnType::CommonName, "cocomo test server");
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server_params.extended_key_usages =
        vec![ExtendedKeyUsagePurpose::ServerAuth];
    let issuer = Issuer::from_params(&ca_params, &ca_key);
    let server_cert = server_params
        .signed_by(&server_key, &issuer)
        .expect("failed to sign test server certificate");

    TestCertificates {
        ca_der: ca_cert.der().to_vec(),
        server_der: server_cert.der().to_vec(),
        server_key_der: server_key.serialize_der(),
    }
}

/// Build the server-side TLS acceptor from the test certificates.
#[expect(
    deprecated,
    reason = "rustls 0.23.49 deprecates the crate-feature default provider \
              builder; ring is the only enabled provider"
)]
fn server_tls_acceptor(certs: &TestCertificates) -> TlsAcceptor {
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(certs.server_der.clone())],
            PrivateKeyDer::try_from(certs.server_key_der.clone())
                .expect("invalid test server private key"),
        )
        .expect("invalid test server TLS configuration");
    TlsAcceptor::from(Arc::new(config))
}

// ---------------------------------------------------------------------------
// Control connection
// ---------------------------------------------------------------------------

/// Trait alias for the boxed control stream so it can be swapped from a
/// plain TCP stream to a TLS stream after `AUTH TLS`.
trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

type BoxStream = Box<dyn AsyncStream>;

fn box_stream<S: AsyncStream + 'static>(stream: S) -> BoxStream {
    Box::new(stream)
}

struct ControlSession {
    reader: Option<BufReader<BoxStream>>,
    acceptor: TlsAcceptor,
    shared: Arc<Shared>,
    tls_active: bool,
    prot_p: bool,
    cwd: String,
    pending_data: Option<TcpListener>,
    restart_offset: u64,
}

impl ControlSession {
    async fn reply(&mut self, line: &str) -> bool {
        let Some(reader) = self.reader.as_mut() else {
            return false;
        };
        reader.get_mut().write_all(line.as_bytes()).await.is_ok()
    }

    async fn run(mut self) {
        if !self.reply("220 cocomo test FTPS server\r\n").await {
            return;
        }
        loop {
            let command = {
                let Some(reader) = self.reader.as_mut() else {
                    return;
                };
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => line.trim_end_matches(['\r', '\n']).to_string(),
                }
            };
            let (name, arg) = split_command(&command);
            let recorded = if arg.is_empty() {
                name.clone()
            } else {
                format!("{name} {arg}")
            };
            self.shared.commands.lock().push(recorded);
            if !self.dispatch(&name, &arg).await {
                return;
            }
        }
    }

    /// Handle one command. Returns `false` if the connection must close.
    async fn dispatch(&mut self, name: &str, arg: &str) -> bool {
        match name {
            "AUTH" => {
                if self.tls_active {
                    return self.reply("503 Already using TLS\r\n").await;
                }
                if !arg.eq_ignore_ascii_case("TLS") {
                    return self
                        .reply("504 Unsupported AUTH mechanism\r\n")
                        .await;
                }
                if !self.reply("234 Proceed with negotiation\r\n").await {
                    return false;
                }
                let Some(reader) = self.reader.take() else {
                    return false;
                };
                let raw = reader.into_inner();
                match self.acceptor.accept(raw).await {
                    Ok(tls) => {
                        self.reader = Some(BufReader::new(box_stream(tls)));
                        self.tls_active = true;
                        true
                    }
                    Err(_) => false,
                }
            }
            "USER" => {
                if !self.tls_active {
                    return self.reply("530 AUTH TLS required\r\n").await;
                }
                self.reply("331 Password required\r\n").await
            }
            "PASS" => {
                if !self.tls_active {
                    return self.reply("530 AUTH TLS required\r\n").await;
                }
                self.reply("230 Logged in\r\n").await
            }
            "PBSZ" => {
                if !self.tls_active {
                    return self.reply("503 AUTH TLS required\r\n").await;
                }
                if arg == "0" {
                    self.reply("200 PBSZ set to 0\r\n").await
                } else {
                    self.reply("501 Invalid PBSZ value\r\n").await
                }
            }
            "PROT" => {
                if !self.tls_active {
                    return self.reply("503 AUTH TLS required\r\n").await;
                }
                match arg.to_ascii_uppercase().as_str() {
                    "P" => {
                        self.prot_p = true;
                        self.reply("200 Protection level set to Private\r\n")
                            .await
                    }
                    "C" => {
                        self.prot_p = false;
                        self.reply("200 Protection level set to Clear\r\n")
                            .await
                    }
                    _ => {
                        self.reply("504 Unsupported protection level\r\n")
                            .await
                    }
                }
            }
            "TYPE" => self.reply("200 Type set\r\n").await,
            "SYST" => self.reply("215 UNIX Type: L8\r\n").await,
            "NOOP" => self.reply("200 NOOP ok\r\n").await,
            "PWD" => {
                let reply = format!("257 \"{}\"\r\n", self.cwd);
                self.reply(&reply).await
            }
            "CWD" => {
                let path = resolve_path(&self.cwd, arg);
                if is_dir(&self.shared, &path) {
                    self.cwd = path;
                    self.reply("250 Directory changed\r\n").await
                } else {
                    self.reply("550 Not a directory\r\n").await
                }
            }
            "SIZE" => {
                let path = resolve_path(&self.cwd, arg);
                let size =
                    self.shared.fs.lock().files.get(&path).map(Vec::len);
                match size {
                    Some(size) => {
                        let reply = format!("213 {size}\r\n");
                        self.reply(&reply).await
                    }
                    None => self.reply("550 Not a regular file\r\n").await,
                }
            }
            "MDTM" => {
                let path = resolve_path(&self.cwd, arg);
                let exists = self.shared.fs.lock().files.contains_key(&path);
                if exists {
                    self.reply("213 20260101000000\r\n").await
                } else {
                    self.reply("550 Not a regular file\r\n").await
                }
            }
            "REST" => match arg.parse::<u64>() {
                Ok(offset) => {
                    self.restart_offset = offset;
                    self.reply("350 Restarting position ok\r\n").await
                }
                Err(_) => self.reply("501 Invalid restart offset\r\n").await,
            },
            "PASV" => {
                if !self.require_prot_p().await {
                    return true;
                }
                match TcpListener::bind("127.0.0.1:0").await {
                    Ok(listener) => {
                        let addr =
                            listener.local_addr().expect("data listener addr");
                        let IpAddr::V4(ip) = addr.ip() else {
                            return self
                                .reply("425 Data listener must be IPv4\r\n")
                                .await;
                        };
                        let port = addr.port();
                        self.pending_data = Some(listener);
                        let reply = format!(
                            "227 Entering Passive Mode \
                             ({},{},{},{},{},{})\r\n",
                            ip.octets()[0],
                            ip.octets()[1],
                            ip.octets()[2],
                            ip.octets()[3],
                            u8::try_from(port >> 8).expect("high port byte"),
                            u8::try_from(port & 0xff).expect("low port byte"),
                        );
                        self.reply(&reply).await
                    }
                    Err(_) => {
                        self.reply("425 Failed to bind data port\r\n").await
                    }
                }
            }
            "NLST" => {
                if !self.require_prot_p().await {
                    return true;
                }
                let Some(listener) = self.pending_data.take() else {
                    return self.reply("425 Use PASV first\r\n").await;
                };
                let path = resolve_path(&self.cwd, arg);
                let Some(names) = list_names(&self.shared, &path) else {
                    return self.reply("550 No such directory\r\n").await;
                };
                let mut payload = String::new();
                for name in names {
                    payload.push_str(&name);
                    payload.push('\n');
                }
                if !self.reply("150 Opening data connection\r\n").await {
                    return false;
                }
                self.transfer_send(listener, payload.into_bytes(), 0).await
            }
            "RETR" => {
                if !self.require_prot_p().await {
                    return true;
                }
                let Some(listener) = self.pending_data.take() else {
                    return self.reply("425 Use PASV first\r\n").await;
                };
                let path = resolve_path(&self.cwd, arg);
                let payload = self.shared.fs.lock().files.get(&path).cloned();
                let Some(payload) = payload else {
                    return self.reply("550 File not found\r\n").await;
                };
                let offset = self.restart_offset;
                self.restart_offset = 0;
                if !self.reply("150 Opening data connection\r\n").await {
                    return false;
                }
                self.transfer_send(listener, payload, offset).await
            }
            "STOR" => {
                if !self.require_prot_p().await {
                    return true;
                }
                let Some(listener) = self.pending_data.take() else {
                    return self.reply("425 Use PASV first\r\n").await;
                };
                let path = resolve_path(&self.cwd, arg);
                if !self.reply("150 Opening data connection\r\n").await {
                    return false;
                }
                self.transfer_receive(listener, path).await
            }
            "QUIT" => {
                let _ = self.reply("221 Bye\r\n").await;
                false
            }
            _ => self.reply("502 Command not implemented\r\n").await,
        }
    }

    /// Enforce that `PROT P` was accepted in strict mode.
    async fn require_prot_p(&mut self) -> bool {
        if self.shared.mode == ServerMode::Strict && !self.prot_p {
            self.reply("521 PROT P required\r\n").await;
            false
        } else {
            true
        }
    }

    /// Send `payload` on a data connection opened by the preceding `PASV`.
    async fn transfer_send(
        &mut self,
        listener: TcpListener,
        payload: Vec<u8>,
        offset: u64,
    ) -> bool {
        let Some(conn) = accept_data(&listener).await else {
            return self
                .reply("425 Failed to establish data connection\r\n")
                .await;
        };
        match self.shared.mode {
            ServerMode::Strict => {
                match timeout(TEST_TIMEOUT, self.acceptor.accept(conn)).await {
                    Ok(Ok(mut stream)) => {
                        self.shared
                            .handshakes
                            .lock()
                            .push(DataHandshake { tls: true });
                        let start = usize::try_from(offset)
                            .unwrap_or(usize::MAX)
                            .min(payload.len());
                        let _ = stream.write_all(&payload[start..]).await;
                        // Send close_notify so the client sees a clean EOF.
                        let _ = stream.shutdown().await;
                        self.reply("226 Transfer complete\r\n").await
                    }
                    Ok(Err(_)) | Err(_) => {
                        self.shared
                            .handshakes
                            .lock()
                            .push(DataHandshake { tls: false });
                        self.reply("425 TLS handshake failed\r\n").await
                    }
                }
            }
            ServerMode::PlaintextTrap => {
                let mut conn = conn;
                let raw = read_raw_payload(&mut conn).await;
                self.shared.plaintext_payload.lock().extend_from_slice(&raw);
                self.shared
                    .handshakes
                    .lock()
                    .push(DataHandshake { tls: false });
                // Speak plaintext on the data channel even though PROT P was
                // acknowledged.
                let _ = conn.write_all(&payload).await;
                let _ = conn.shutdown().await;
                self.reply("226 Transfer complete\r\n").await
            }
        }
    }

    /// Receive file content on a data connection opened by `PASV`.
    async fn transfer_receive(
        &mut self,
        listener: TcpListener,
        path: String,
    ) -> bool {
        let Some(conn) = accept_data(&listener).await else {
            return self
                .reply("425 Failed to establish data connection\r\n")
                .await;
        };
        match self.shared.mode {
            ServerMode::Strict => {
                match timeout(TEST_TIMEOUT, self.acceptor.accept(conn)).await {
                    Ok(Ok(mut stream)) => {
                        self.shared
                            .handshakes
                            .lock()
                            .push(DataHandshake { tls: true });
                        let mut content = Vec::new();
                        let mut buf = [0u8; 8192];
                        loop {
                            match stream.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    content.extend_from_slice(&buf[..n]);
                                }
                            }
                        }
                        insert_file(&self.shared, &path, content);
                        self.reply("226 Transfer complete\r\n").await
                    }
                    Ok(Err(_)) | Err(_) => {
                        self.shared
                            .handshakes
                            .lock()
                            .push(DataHandshake { tls: false });
                        self.reply("425 TLS handshake failed\r\n").await
                    }
                }
            }
            ServerMode::PlaintextTrap => {
                let mut conn = conn;
                let raw = read_raw_payload(&mut conn).await;
                self.shared.plaintext_payload.lock().extend_from_slice(&raw);
                self.shared
                    .handshakes
                    .lock()
                    .push(DataHandshake { tls: false });
                let _ = conn.shutdown().await;
                self.reply("226 Transfer complete\r\n").await
            }
        }
    }
}

/// Split a command line into its uppercased name and trimmed argument.
fn split_command(command: &str) -> (String, String) {
    match command.split_once(' ') {
        Some((name, arg)) => {
            (name.to_ascii_uppercase(), arg.trim().to_string())
        }
        None => (command.to_ascii_uppercase(), String::new()),
    }
}

/// Accept the data connection for a pending transfer.
async fn accept_data(listener: &TcpListener) -> Option<TcpStream> {
    match timeout(TEST_TIMEOUT, listener.accept()).await {
        Ok(Ok((conn, _))) => Some(conn),
        _ => None,
    }
}

/// Read raw bytes from a data connection until EOF or an idle timeout.
async fn read_raw_payload(stream: &mut TcpStream) -> Vec<u8> {
    let mut payload = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match timeout(TRAP_IDLE_TIMEOUT, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => payload.extend_from_slice(&buf[..n]),
            Ok(Err(_)) => break,
        }
    }
    payload
}

// ---------------------------------------------------------------------------
// In-memory file system helpers
// ---------------------------------------------------------------------------

/// Resolve `arg` relative to the session's current directory.
fn resolve_path(cwd: &str, arg: &str) -> String {
    let arg = arg.trim();
    let raw = if arg.is_empty() {
        cwd.to_string()
    } else if arg.starts_with('/') {
        arg.to_string()
    } else if cwd == "/" {
        format!("/{arg}")
    } else {
        format!("{cwd}/{arg}")
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        "/".to_string()
    } else {
        format!("/{}", parts.join("/"))
    }
}

/// Return the parent directory of a normalized absolute path.
fn parent_path(path: &str) -> &str {
    match path.rfind('/') {
        Some(0) | None => "/",
        Some(idx) => &path[..idx],
    }
}

/// Return the final path component.
fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Check whether `path` is a known directory.
fn is_dir(shared: &Shared, path: &str) -> bool {
    path == "/" || shared.fs.lock().dirs.contains(path)
}

/// Insert a file, creating its parent directories implicitly.
fn insert_file(shared: &Shared, path: &str, content: Vec<u8>) {
    let mut fs = shared.fs.lock();
    let mut current = path.to_string();
    while current != "/" {
        let parent = parent_path(&current).to_string();
        fs.dirs.insert(parent.clone());
        current = parent;
    }
    fs.files.insert(path.to_string(), content);
}

/// Names returned by `NLST` for the given absolute path.
fn list_names(shared: &Shared, path: &str) -> Option<Vec<String>> {
    let fs = shared.fs.lock();
    if fs.files.contains_key(path) {
        return Some(vec![file_name(path).to_string()]);
    }
    let is_directory = path == "/" || fs.dirs.contains(path);
    if !is_directory {
        return None;
    }
    let mut names: Vec<String> = fs
        .files
        .keys()
        .filter(|file| parent_path(file) == path)
        .map(|file| file_name(file).to_string())
        .collect();
    names.extend(
        fs.dirs
            .iter()
            .filter(|dir| *dir != "/" && parent_path(dir) == path)
            .map(|dir| file_name(dir).to_string()),
    );
    names.sort();
    names.dedup();
    Some(names)
}
