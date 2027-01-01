// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! In-process servers and fixtures shared by provider tests.
//!
//! The remote providers ([`FtpFs`](crate::ftp::FtpFs),
//! [`SftpFs`](crate::sftp::SftpFs)) cannot be exercised against real
//! servers in unit tests, so this module hosts minimal hermetic
//! stand-ins: a scripted FTP server speaking the command subset
//! `FtpFs` sends, and an in-process SFTP-over-SSH server serving one
//! in-memory file at every path. The cross-provider read contract
//! (see `read_contract`) runs against both.

use std::{
    collections::HashMap,
    future::Future,
    net::SocketAddr,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use russh::{
    Channel, ChannelId,
    keys::{Algorithm, PrivateKey},
    server::{
        ChannelOpenHandle, Config as SshServerConfig, Handler as SshHandler,
        Msg, Server as SshServer, Session,
    },
};
use russh_sftp::{
    protocol::{
        Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags,
        SftpHandle, Status, StatusCode, Version,
    },
    server::{Handler as SftpHandler, run as run_sftp_server},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream, tcp::OwnedWriteHalf},
};

use crate::{ftp::FtpConfig, sftp::SftpConfig};

/// Generous timeout for every await that must complete during a test.
pub(crate) const FTP_TEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Deterministic file content: byte `i` is `(i % 251) as u8`.
pub(crate) fn data_file(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

// ---------------------------------------------------------------------------
// Scripted FTP server
// ---------------------------------------------------------------------------

/// The data connection of a `RETR`. The write half produces the
/// transfer payload; the read half stays unused on the side.
type DataConn = OwnedWriteHalf;

type TransferBody = Arc<
    dyn Fn(u64, DataConn) -> Pin<Box<dyn Future<Output = ()> + Send>>
        + Send
        + Sync,
>;

/// A minimal scripted FTP server for streaming tests.
///
/// Handles the command subset [`FtpFs`](crate::ftp::FtpFs) sends before
/// and during a download (`USER`/`PASS`, `SYST`, `TYPE`, `PWD`/`CWD`,
/// `PASV`, `REST`, `RETR`) in passive mode. The `RETR` payload is
/// produced by a caller-supplied closure so a test can stall
/// mid-transfer or observe the client hanging up early. Records the
/// offset of the last `REST` seen, so tests can assert the range start
/// reaches the server. Answers `SIZE` with the file size given to
/// [`TestFtpServer::start_with_size`] and counts the `RETR` commands,
/// so tests can assert ranged reads clamp to the file size and issue
/// no transfer past EOF.
pub(crate) struct TestFtpServer {
    port: u16,
    /// Number of `RETR` commands this server has seen. Tests asserting
    /// that a read transfers no data check this after the read.
    pub(crate) retr_count: Arc<AtomicUsize>,
}

impl TestFtpServer {
    pub(crate) async fn start<F, Fut>(body: F) -> Self
    where
        F: Fn(u64, OwnedWriteHalf) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        Self::start_with_size(body, 0).await
    }

    pub(crate) async fn start_with_size<F, Fut>(
        body: F,
        file_size: usize,
    ) -> Self
    where
        F: Fn(u64, OwnedWriteHalf) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind test FTP server");
        let port = listener.local_addr().expect("local addr").port();
        let body: TransferBody =
            Arc::new(move |offset, stream| Box::pin(body(offset, stream)));
        let retr_count = Arc::new(AtomicUsize::new(0));
        tokio::spawn(Self::serve(
            listener,
            body,
            file_size,
            Arc::clone(&retr_count),
        ));
        Self { port, retr_count }
    }

    pub(crate) fn config(&self) -> FtpConfig {
        FtpConfig {
            host: "127.0.0.1".into(),
            port: self.port,
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: None,
        }
    }

    async fn serve(
        listener: TcpListener,
        body: TransferBody,
        file_size: usize,
        retr_count: Arc<AtomicUsize>,
    ) {
        loop {
            let (control, _) = listener
                .accept()
                .await
                .expect("failed to accept control connection");
            let body = Arc::clone(&body);
            let retr_count = Arc::clone(&retr_count);
            tokio::spawn(Self::serve_connection(
                control, body, file_size, retr_count,
            ));
        }
    }

    async fn serve_connection(
        control: TcpStream,
        body: TransferBody,
        file_size: usize,
        retr_count: Arc<AtomicUsize>,
    ) {
        let (reader, mut writer) = control.into_split();
        let _ = writer.write_all(b"220 test server\r\n").await;
        let mut reader = BufReader::new(reader);
        let mut rest_offset: u64 = 0;
        let mut pending_data: Option<OwnedWriteHalf> = None;
        // One data listener per control connection, reported by every
        // PASV and accepted once per transfer.
        let data_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind test data port");
        let addr = data_listener.local_addr().expect("test data port addr");
        let std::net::IpAddr::V4(data_ip) = addr.ip() else {
            panic!("test data port must be IPv4");
        };
        let data_port = addr.port();
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                return; // client hung up
            }
            let cmd = line.trim_end_matches("\r\n").to_string();
            let (name, arg) = match cmd.split_once(' ') {
                Some((name, arg)) => (name, arg),
                None => (cmd.as_str(), ""),
            };
            let reply = match name.to_ascii_uppercase().as_str() {
                "USER" | "PASS" => Some("230 logged in\r\n"),
                "SYST" => Some("215 UNIX Type: L8\r\n"),
                "TYPE" => Some("200 Type set\r\n"),
                "PWD" => Some("257 \"/\"\r\n"),
                "CWD" => {
                    // Only the fixture root exists. `FtpFs::stat_path`
                    // detects files by a rejected `CWD`, so non-root
                    // paths must not be accepted.
                    if matches!(arg.trim(), "" | "." | "/") {
                        Some("250 Directory changed\r\n")
                    } else {
                        Some("550 Not a directory\r\n")
                    }
                }
                "NOOP" => Some("200 NOOP ok\r\n"),
                "QUIT" => Some("221 Bye\r\n"),
                "REST" => {
                    rest_offset = arg.trim().parse::<u64>().unwrap_or(0);
                    Some("350 Restarting position ok\r\n")
                }
                "SIZE" => {
                    // The reply text is computed per command; leaking
                    // a few bytes per `SIZE` in a test server is fine.
                    let reply: &'static str =
                        format!("213 {file_size}\r\n").leak();
                    Some(reply)
                }
                // Data-connection commands are handled below.
                _ => None,
            };
            if let Some(reply) = reply {
                if writer.write_all(reply.as_bytes()).await.is_err() {
                    return;
                }
                continue;
            }
            let stop = match name.to_ascii_uppercase().as_str() {
                "PASV" => {
                    // RFC 959 h11: host and port in ASCII, port as
                    // high byte, low byte.
                    let reply = format!(
                        "227 Entering Passive Mode ({},{},{},{},{},{})\r\n",
                        data_ip.octets()[0],
                        data_ip.octets()[1],
                        data_ip.octets()[2],
                        data_ip.octets()[3],
                        u8::try_from(data_port >> 8)
                            .expect("high data port byte"),
                        u8::try_from(data_port & 0xff)
                            .expect("low data port byte"),
                    );
                    if writer.write_all(reply.as_bytes()).await.is_err() {
                        return;
                    }
                    let accepted = tokio::time::timeout(
                        FTP_TEST_TIMEOUT,
                        data_listener.accept(),
                    )
                    .await
                    .expect("timed out waiting for data connection");
                    match accepted {
                        Ok((data, _)) => {
                            // Keep only the write half: dropping the
                            // read half closes the whole data socket,
                            // which is how the server notices a client
                            // hangup.
                            pending_data = Some(data.into_split().1);
                            Ok(())
                        }
                        Err(e) => {
                            writer
                                .write_all(format!("425 {e}\r\n").as_bytes())
                                .await
                        }
                    }
                }
                "RETR" => {
                    retr_count.fetch_add(1, Ordering::Relaxed);
                    let Some(stream) = pending_data.take() else {
                        let _ = writer.write_all(b"425 no data\r\n").await;
                        return;
                    };
                    if writer
                        .write_all(b"125 Data connection opened\r\n")
                        .await
                        .is_err()
                    {
                        return;
                    }
                    let offset = rest_offset;
                    rest_offset = 0;
                    body(offset, stream).await;
                    // Best-effort transfer-complete reply: a client
                    // that hung up early cannot receive it.
                    writer.write_all(b"226 Transfer complete\r\n").await
                }
                _ => {
                    writer.write_all(b"502 Command not implemented\r\n").await
                }
            };
            if stop.is_err() {
                return;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// In-process SFTP server
// ---------------------------------------------------------------------------

/// A minimal hermetic SFTP server for provider tests.
///
/// Listens on an ephemeral loopback port, authenticates every password
/// login, and serves one in-memory file at every path over the `sftp`
/// subsystem (Ed25519 host key generated per server, never written to
/// disk). Tests point [`SftpFs`](crate::sftp::SftpFs) at
/// [`Self::config`] after placing [`Self::known_hosts_line`] in the
/// `known_hosts` of a temporary trust-anchor home (selected through
/// [`TEST_TRUST_ANCHOR_HOME_ENV`](crate::sftp::TEST_TRUST_ANCHOR_HOME_ENV);
/// the client verifies host keys against the real user file otherwise,
/// which is neither hermetic nor reproducible).
pub(crate) struct TestSftpServer {
    port: u16,
    known_hosts_line: String,
}

impl TestSftpServer {
    /// Start a server serving `content` at every path.
    pub(crate) async fn start(content: Vec<u8>) -> Self {
        let host_key =
            PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
                .expect("generated Ed25519 host key");
        let key_b64 = STANDARD
            .encode(host_key.public_key().to_bytes().expect("public key"));
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind test SFTP server");
        let port = listener.local_addr().expect("local addr").port();
        // The listener must outlive `run_on_socket`'s borrow, so both
        // live inside one task. The server never shuts down; the task
        // is dropped when the test runtime ends.
        tokio::spawn(async move {
            let mut server = SshTestServer {
                content: Arc::new(content),
            };
            let mut config = SshServerConfig::default();
            // A rejecting login must not stall a test by a second.
            config.auth_rejection_time = Duration::ZERO;
            config.keys = vec![host_key];
            let _ = server.run_on_socket(Arc::new(config), &listener).await;
        });
        Self {
            port,
            // `hostkeys` entries for non-default ports use the bracket
            // form, like OpenSSH.
            known_hosts_line: format!(
                "[127.0.0.1]:{port} ssh-ed25519 {key_b64}\n"
            ),
        }
    }

    pub(crate) fn config(&self) -> SftpConfig {
        SftpConfig {
            host: "127.0.0.1".into(),
            port: self.port,
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        }
    }

    /// The `known_hosts` line authenticating this server's host key.
    pub(crate) fn known_hosts_line(&self) -> &str {
        &self.known_hosts_line
    }
}

/// The SSH acceptor: accepts every password login and runs the SFTP
/// subsystem on each session channel.
struct SshTestServer {
    content: Arc<Vec<u8>>,
}

impl SshServer for SshTestServer {
    type Handler = SshTestHandler;

    fn new_client(&mut self, _peer: Option<SocketAddr>) -> Self::Handler {
        SshTestHandler {
            content: Arc::clone(&self.content),
            channels: HashMap::new(),
        }
    }
}

struct SshTestHandler {
    content: Arc<Vec<u8>>,
    channels: HashMap<ChannelId, Channel<Msg>>,
}

impl SshHandler for SshTestHandler {
    type Error = russh::Error;

    async fn auth_password(
        &mut self,
        _user: &str,
        _password: &str,
    ) -> Result<russh::server::Auth, Self::Error> {
        // Test server: every credential is good.
        Ok(russh::server::Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let id = channel.id();
        reply.accept().await;
        self.channels.insert(id, channel);
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            return session.channel_failure(channel_id);
        }
        // Take the channel out before answering: the SFTP protocol
        // takes over the channel stream from here on, and a dropped
        // channel closes the connection.
        let Some(channel) = self.channels.remove(&channel_id) else {
            return Ok(());
        };
        session.channel_success(channel_id)?;
        run_sftp_server(
            channel.into_stream(),
            SftpTestHandler {
                content: Arc::clone(&self.content),
            },
        )
        .await;
        Ok(())
    }
}

/// The SFTP handler serving one in-memory file at every path.
///
/// Only the requests the [`SftpFs`](crate::sftp::SftpFs) client makes
/// for host key checks and reads are implemented: `INIT`, `REALPATH`,
/// `STAT`/`LSTAT`/`FSTAT`, `OPEN`, `READ`, `CLOSE`. Every handle
/// refers to the same in-memory file, so no per-handle bookkeeping is
/// needed for a single-file fixture.
struct SftpTestHandler {
    content: Arc<Vec<u8>>,
}

impl SftpTestHandler {
    /// Attributes for a path: the root is a directory, everything else
    /// is the served file.
    fn attrs_for(&self, path: &str) -> FileAttributes {
        let mut attrs = FileAttributes::default();
        if path == "/" {
            attrs.set_dir(true);
        } else {
            attrs.set_regular(true);
            attrs.size = Some(self.content.len() as u64);
        }
        attrs
    }

    /// `path` as an absolute server path (the fixture has no cwd).
    fn canonical(path: &str) -> String {
        if path == "/" {
            "/".to_string()
        } else {
            format!("/{}", path.trim_matches('/'))
        }
    }
}

impl SftpHandler for SftpTestHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version {
            version,
            extensions: HashMap::new(),
        })
    }

    async fn stat(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<Attrs, Self::Error> {
        let attrs = self.attrs_for(&path);
        Ok(Attrs { id, attrs })
    }

    async fn lstat(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<Attrs, Self::Error> {
        let attrs = self.attrs_for(&path);
        Ok(Attrs { id, attrs })
    }

    async fn fstat(
        &mut self,
        id: u32,
        _handle: SftpHandle,
    ) -> Result<Attrs, Self::Error> {
        let mut attrs = FileAttributes::default();
        attrs.set_regular(true);
        attrs.size = Some(self.content.len() as u64);
        Ok(Attrs { id, attrs })
    }

    async fn realpath(
        &mut self,
        id: u32,
        path: String,
    ) -> Result<Name, Self::Error> {
        let canonical = Self::canonical(&path);
        Ok(Name {
            id,
            files: vec![File::dummy(canonical)],
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: String,
        _pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        if Self::canonical(&filename) == "/" {
            // The fixture is a single file; its root cannot be opened.
            return Err(StatusCode::PermissionDenied);
        }
        Ok(Handle {
            id,
            handle: SftpHandle::from(&"fixture-file"),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        _handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= self.content.len() {
            // Draft-3 clients treat this status as end of file.
            return Err(StatusCode::Eof);
        }
        let end = start.saturating_add(len as usize).min(self.content.len());
        Ok(Data {
            id,
            data: self.content[start..end].to_vec(),
        })
    }

    async fn close(
        &mut self,
        id: u32,
        _handle: SftpHandle,
    ) -> Result<Status, Self::Error> {
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::*;

    #[tokio::test]
    async fn sftp_server_serves_in_memory_file() {
        let content = data_file(1000);
        let server = TestSftpServer::start(content.clone()).await;
        // Point the client's host key check at this server only.
        let home = TempDir::new().expect("temp HOME");
        let ssh_dir = home.path().join(".ssh");
        fs_err::create_dir(&ssh_dir).expect("create .ssh");
        fs_err::write(ssh_dir.join("known_hosts"), server.known_hosts_line())
            .expect("write known_hosts");
        let home_dir = home.path().display().to_string();
        temp_env::async_with_vars(
            [
                ("HOME", Some(home_dir.as_str())),
                (
                    crate::sftp::TEST_TRUST_ANCHOR_HOME_ENV,
                    Some(home_dir.as_str()),
                ),
                ("SSH_AUTH_SOCK", None::<&str>),
            ],
            async {
                let fs = crate::sftp::SftpFs::new("test", server.config());
                let path = Path::new("/data.bin");
                let got = fs.read(path, None).await.expect("full read");
                assert_eq!(got.as_ref(), &content[..]);
                let partial =
                    fs.read(path, Some(10..20)).await.expect("ranged read");
                assert_eq!(&partial[..], &content[10..20]);
            },
        )
        .await;
    }
}
