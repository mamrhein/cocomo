// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Cross-provider contract tests for [`NodeFileSystem::read_node`] range
//! handling.
//!
//! Every provider that can serve a file must implement the same range
//! contract, no matter how it stores content:
//!
//! - An absent range yields the whole file.
//! - A bounded range yields exactly the addressed bytes.
//! - A range end past EOF is clamped to the file size, so a huge end (e.g.
//!   `u64::MAX`) never causes an allocation or transfer beyond EOF.
//! - A range start at or past EOF yields empty bytes.
//! - An inverted or empty range (`start >= end`) is rejected with
//!   [`FsError::InvalidArgument`] before any I/O.
//!
//! The contract runs against every provider that is testable without a
//! live server: [`LocalFs`](crate::LocalFs) on a temp file,
//! [`MockFs`](crate::mockfs::MockFs) on generated content,
//! [`ZipFs`](crate::ZipFs) on a generated archive,
//! [`FtpFs`](crate::ftp::FtpFs) against the scripted in-process server,
//! and [`SftpFs`](crate::sftp::SftpFs) against the hermetic loopback
//! SFTP server (both from [`test_support`](crate::test_support)).

use std::path::Path;

use bytes::Bytes;
use tokio::io::AsyncWriteExt;

use crate::{
    LocalFs, MockFs, ZipFs, error::FsError, fs::NodeFileSystem,
    identity::FileId,
};

/// A provider specialized to the contract's node id type.
trait ContractFs: NodeFileSystem<Nid = u64> {}

impl ContractFs for LocalFs {}
impl ContractFs for MockFs {}
impl ContractFs for ZipFs {}
impl ContractFs for crate::ftp::FtpFs {}
impl ContractFs for crate::sftp::SftpFs {}

/// The provider-independent part of the contract.
async fn run_read_node_contract(fs: &impl ContractFs, id: FileId<u64>) {
    // An absent range yields the whole file.
    assert_eq!(
        fs.read_node(id, None).await.unwrap(),
        Bytes::from_static(b"hello world")
    );
    // A bounded range yields exactly the addressed bytes.
    assert_eq!(
        fs.read_node(id, Some(6..11)).await.unwrap(),
        Bytes::from_static(b"world")
    );
    // A range end past EOF is clamped to the file size.
    assert_eq!(
        fs.read_node(id, Some(8..100)).await.unwrap(),
        Bytes::from_static(b"rld")
    );
    // The maximal range yields the whole file without allocating
    // beyond EOF (issue #189: FTP aborted the process here).
    assert_eq!(
        fs.read_node(id, Some(0..u64::MAX)).await.unwrap(),
        Bytes::from_static(b"hello world")
    );
    // A range start at or past EOF yields empty bytes.
    assert!(fs.read_node(id, Some(11..20)).await.unwrap().is_empty());
    assert!(fs.read_node(id, Some(100..200)).await.unwrap().is_empty());
    // Inverted or empty ranges are rejected.
    #[expect(
        clippy::reversed_empty_ranges,
        reason = "exercise range validation"
    )]
    {
        let err = fs.read_node(id, Some(5..5)).await.unwrap_err();
        assert!(matches!(err, FsError::InvalidArgument { .. }));
        let err = fs.read_node(id, Some(7..3)).await.unwrap_err();
        assert!(matches!(err, FsError::InvalidArgument { .. }));
    }
}

/// Resolve `file` and run the contract against `fs`.
async fn run_read_node_contract_with(fs: &impl ContractFs, file: &Path) {
    let id = fs.resolve_path(file).await.unwrap();
    run_read_node_contract(fs, FileId::new(*id.get())).await;
}

#[tokio::test]
async fn local_read_node_contract() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs_err::create_dir_all(&base).unwrap();
    fs_err::write(base.join("data.txt"), b"hello world").unwrap();
    let fs = LocalFs::new("contract");
    run_read_node_contract_with(&fs, &base.join("data.txt")).await;
}

#[tokio::test]
async fn mock_read_node_contract() {
    let fs = MockFs::new("contract").with_file("/data.txt", "hello world");
    run_read_node_contract_with(&fs, Path::new("/data.txt")).await;
}

#[tokio::test]
async fn zip_read_node_contract() {
    // A single-entry archive holding exactly the contract's content.
    let dir = tempfile::tempdir().unwrap();
    let archive = dir.path().join("contract.zip");
    {
        use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
        let file = fs_err::File::create(&archive).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored);
        zw.start_file("data.txt", opts).unwrap();
        std::io::Write::write_all(&mut zw, b"hello world").unwrap();
        zw.finish().unwrap();
    }
    let fs = ZipFs::open(&archive).unwrap();
    run_read_node_contract_with(&fs, Path::new("/data.txt")).await;
}

#[tokio::test]
async fn ftp_read_node_contract() {
    // The scripted server answers `SIZE` with the file size and serves
    // the content from the `REST` offset, mirroring a compliant server.
    let content = b"hello world".to_vec();
    let server = crate::test_support::TestFtpServer::start_with_size(
        move |offset: u64, mut stream: tokio::net::tcp::OwnedWriteHalf| {
            let full = content.clone();
            async move {
                let from = usize::try_from(offset).unwrap_or(usize::MAX);
                if from < full.len() {
                    let _ = stream.write_all(&full[from..]).await;
                }
            }
        },
        11,
    )
    .await;
    let fs = crate::ftp::FtpFs::new("contract", server.config());
    run_read_node_contract_with(&fs, Path::new("/data.txt")).await;
}

#[tokio::test]
async fn sftp_read_node_contract() {
    let server =
        crate::test_support::TestSftpServer::start(b"hello world".to_vec())
            .await;
    // Point the client's host key check at this server only, and keep a
    // real `ssh-agent` out of the picture.
    let home = tempfile::tempdir().expect("temp HOME");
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
            let fs = crate::sftp::SftpFs::new("contract", server.config());
            run_read_node_contract_with(&fs, Path::new("/data.txt")).await;
        },
    )
    .await;
}
