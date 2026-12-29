// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Shared stream helpers for provider file reads.
//!
//! These helpers keep provider content streams lazy and memory-bounded so
//! size-capped transfers never materialize whole files: [`read_to_stream`]
//! pulls an async reader in fixed-size chunks only as the consumer asks
//! for them, capping the total at the requested range length.

use std::{io, sync::Arc};

use bytes::Bytes;
use futures::{Stream, stream};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::error::{FsError, Result};

/// Chunk size used when streaming file content to consumers: large enough to
/// keep per-chunk overhead low, small enough that no single chunk may be
/// allocated from untrusted, attacker-controlled size declarations.
pub(crate) const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Progress of a [`read_to_stream`] consumer.
struct ReadState<R> {
    reader: R,
    /// Bytes still owed before the stream may end.
    remaining: u64,
    /// Items forced out after a hard read failure: data read before the
    /// failure and the mapped error must both be emitted before the stream
    /// ends.
    tail: std::vec::IntoIter<Result<Bytes>>,
}

/// Convert an async reader into a lazy stream of byte chunks.
///
/// The contract providers rely on:
/// - Nothing is read before the stream's first poll, and each poll reads at
///   most one [`STREAM_CHUNK_SIZE`] chunk, so the producer never runs ahead of
///   the consumer.
/// - At most `limit` bytes are read in total; the stream ends early at EOF. A
///   `limit` of [`u64::MAX`] means unbounded.
/// - Reads interrupted by [`io::ErrorKind::Interrupted`] are retried.
/// - On a hard read error the stream yields the error mapped through `map_err`
///   (which attaches the provider's path and operation context) once and then
///   ends.
pub(crate) fn read_to_stream<R, M>(
    reader: R,
    limit: u64,
    map_err: M,
) -> impl Stream<Item = Result<Bytes>> + Send
where
    R: AsyncRead + Unpin + Send + 'static,
    M: FnMut(io::Error) -> FsError + Send + 'static,
{
    // The `unfold` closure is `FnMut` but its returned future must own its
    // captures, so keep the error mapper behind a shared lock.
    let map_err = Arc::new(std::sync::Mutex::new(map_err));
    let state = ReadState {
        reader,
        remaining: limit,
        tail: Vec::new().into_iter(),
    };
    stream::unfold(state, move |mut state| {
        let map_err = Arc::clone(&map_err);
        async move {
            if let Some(item) = state.tail.next() {
                return Some((item, state));
            }
            if state.remaining == 0 {
                return None;
            }
            let want = usize::try_from(state.remaining)
                .unwrap_or(usize::MAX)
                .min(STREAM_CHUNK_SIZE);
            let mut buf = vec![0u8; want];
            let mut filled = 0usize;
            loop {
                match state.reader.read(&mut buf[filled..]).await {
                    Ok(0) => break,
                    Ok(n) => {
                        filled += n;
                        if filled == want {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        // Emit any data read before the failure, then the
                        // mapped error, and end.
                        let mut items = Vec::with_capacity(2);
                        if filled > 0 {
                            buf.truncate(filled);
                            items.push(Ok(Bytes::from(buf)));
                        }
                        let mut mapper =
                            map_err.lock().expect("stream error mapper lock");
                        items.push(Err(mapper(e)));
                        state.tail = items.into_iter();
                        let item = state.tail.next().expect("one item");
                        return Some((item, state));
                    }
                }
            }
            if filled == 0 {
                // Clean EOF: end the stream without yielding anything.
                return None;
            }
            buf.truncate(filled);
            state.remaining -= filled as u64;
            Some((Ok(Bytes::from(buf)), state))
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    };

    use futures::StreamExt;
    use tokio::io::ReadBuf;

    use super::*;

    /// Shared counters of an instrumented [`TrackedReader`].
    #[derive(Clone, Default)]
    struct ReadStats {
        /// Total bytes handed out so far.
        total_read: Arc<AtomicU64>,
        /// Number of `poll_read` calls that returned data.
        read_calls: Arc<AtomicUsize>,
        /// Largest amount handed out by a single call.
        max_read: Arc<AtomicUsize>,
    }

    impl ReadStats {
        fn total(&self) -> u64 {
            self.total_read.load(Ordering::Relaxed)
        }

        fn calls(&self) -> usize {
            self.read_calls.load(Ordering::Relaxed)
        }
    }

    /// In-memory [`AsyncRead`] handle that records every byte it hands out.
    ///
    /// Caps each call so the fill loop has to issue several reads, like a
    /// real socket would.
    struct TrackedReader {
        data: Bytes,
        pos: usize,
        stats: ReadStats,
        /// Fail with a hard error once this many bytes were handed out;
        /// `usize::MAX` never fails.
        fail_after: usize,
    }

    impl TrackedReader {
        fn new(data: Bytes) -> (Self, ReadStats) {
            let stats = ReadStats::default();
            (
                Self {
                    data,
                    pos: 0,
                    stats: stats.clone(),
                    fail_after: usize::MAX,
                },
                stats,
            )
        }
    }

    impl AsyncRead for TrackedReader {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            let served = self.pos;
            if served >= self.fail_after {
                return std::task::Poll::Ready(Err(io::Error::other(
                    "simulated read failure",
                )));
            }
            let remaining = &self.data[self.pos..];
            // Hand out at most 4 KiB per call, like a partial socket read,
            // and never past the failure boundary.
            let n = remaining
                .len()
                .min(buf.remaining())
                .min(4 * 1024)
                .min(self.fail_after - served);
            if n > 0 {
                buf.put_slice(&remaining[..n]);
                self.pos += n;
                self.stats.total_read.fetch_add(n as u64, Ordering::Relaxed);
                self.stats.read_calls.fetch_add(1, Ordering::Relaxed);
                self.stats.max_read.fetch_max(n, Ordering::Relaxed);
            }
            std::task::Poll::Ready(Ok(()))
        }
    }

    fn map_io_err(e: io::Error) -> FsError {
        FsError::Io {
            operation: crate::error::FsOperation::Read,
            path: "/tracked".into(),
            message: e.to_string(),
        }
    }

    fn pattern_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// A large reader is streamed as multiple bounded chunks that
    /// reproduce the content, and no single read exceeds the chunk size.
    #[tokio::test]
    async fn read_to_stream_streams_large_content_in_bounded_chunks() {
        const SIZE: usize = 1024 * 1024;
        let content = Bytes::from(pattern_bytes(SIZE));
        let (reader, stats) = TrackedReader::new(content.clone());

        let mut stream =
            Box::pin(read_to_stream(reader, u64::MAX, map_io_err));
        let mut out = Vec::new();
        let mut chunks = 0usize;
        while let Some(item) = stream.next().await {
            let chunk = item.unwrap();
            assert!(
                chunk.len() <= STREAM_CHUNK_SIZE,
                "chunk of {} bytes exceeds the cap",
                chunk.len()
            );
            out.extend_from_slice(&chunk);
            chunks += 1;
        }
        assert_eq!(out, content.as_ref());
        assert!(chunks > 1, "expected multiple chunks, got {chunks}");
        assert_eq!(stats.total(), SIZE as u64);
        assert!(stats.max_read.load(Ordering::Relaxed) <= STREAM_CHUNK_SIZE);
    }

    /// Nothing is read before the first poll, and a single poll advances
    /// the reader by at most one chunk: the stream never runs ahead of
    /// the consumer.
    #[tokio::test]
    async fn read_to_stream_reads_lazily() {
        let content = Bytes::from(pattern_bytes(4 * STREAM_CHUNK_SIZE));
        let (reader, stats) = TrackedReader::new(content);

        let mut stream =
            Box::pin(read_to_stream(reader, u64::MAX, map_io_err));
        assert_eq!(stats.total(), 0, "read before the first poll");
        assert_eq!(stats.calls(), 0, "polled before the first poll");

        let first = stream.next().await.expect("first chunk").unwrap();
        assert_eq!(first.len(), STREAM_CHUNK_SIZE);
        assert!(
            stats.total() <= STREAM_CHUNK_SIZE as u64,
            "first poll read {} bytes, more than one chunk",
            stats.total()
        );
    }

    /// A bounded limit stops the reader exactly at `limit`: never more
    /// than the requested bytes are read from the source.
    #[tokio::test]
    async fn read_to_stream_stops_at_limit() {
        const LIMIT: u64 = 1000;
        let content = Bytes::from(pattern_bytes(1024 * 1024));
        let (reader, stats) = TrackedReader::new(content.clone());

        let mut stream = Box::pin(read_to_stream(reader, LIMIT, map_io_err));
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.unwrap());
        }
        assert_eq!(out, &content[..LIMIT as usize]);
        assert_eq!(stats.total(), LIMIT, "read past the limit");
    }

    /// A range spanning several chunks is served with zero slack: exactly
    /// the range length is read from the source, in whole chunks plus a
    /// final partial one. This is the property `SftpFs::read_stream` relies
    /// on after seeking to the range start.
    #[tokio::test]
    async fn read_to_stream_bounded_range_reads_exactly_the_range() {
        const RANGE: u64 =
            3 * STREAM_CHUNK_SIZE as u64 + STREAM_CHUNK_SIZE as u64 / 2;
        let content = Bytes::from(pattern_bytes(4 * STREAM_CHUNK_SIZE));
        let (reader, stats) = TrackedReader::new(content.clone());

        let mut stream = Box::pin(read_to_stream(reader, RANGE, map_io_err));
        let mut out = Vec::new();
        let mut chunks = 0usize;
        while let Some(item) = stream.next().await {
            let chunk = item.unwrap();
            assert!(chunk.len() <= STREAM_CHUNK_SIZE);
            out.extend_from_slice(&chunk);
            chunks += 1;
        }
        assert_eq!(out, &content[..RANGE as usize]);
        assert_eq!(chunks, 4, "three full chunks plus a half chunk");
        assert_eq!(
            stats.total(),
            RANGE,
            "must not read past the requested range"
        );
    }

    /// A hard read error surfaces once as a mapped [`FsError`] and ends
    /// the stream; chunks produced before the error are preserved.
    #[tokio::test]
    async fn read_to_stream_reports_error_once_then_ends() {
        // Not a multiple of the 4 KiB per-call cap of `TrackedReader`, so
        // the failure lands mid-chunk.
        const FAIL_AFTER: usize = 10 * 1024 + 1024;
        let content = Bytes::from(pattern_bytes(1024 * 1024));
        let (mut reader, stats) = TrackedReader::new(content);
        reader.fail_after = FAIL_AFTER;

        let mut stream =
            Box::pin(read_to_stream(reader, u64::MAX, map_io_err));
        let mut out = Vec::new();
        let mut last: Option<FsError> = None;
        let mut items = 0usize;
        while let Some(item) = stream.next().await {
            items += 1;
            match item {
                Ok(chunk) => out.extend_from_slice(&chunk),
                Err(e) => {
                    last = Some(e);
                    break;
                }
            }
        }
        assert!(matches!(last, Some(FsError::Io { .. })));
        // The reader served exactly `FAIL_AFTER` bytes before it started
        // failing, and all of them made it through before the error.
        assert_eq!(out, pattern_bytes(FAIL_AFTER).as_slice());
        assert_eq!(stats.total(), FAIL_AFTER as u64);
        assert!(items >= 2, "expected data chunks before the error");
    }

    /// An empty reader yields no items at all.
    #[tokio::test]
    async fn read_to_stream_empty_reader_yields_nothing() {
        let (reader, stats) = TrackedReader::new(Bytes::new());
        let mut stream =
            Box::pin(read_to_stream(reader, u64::MAX, map_io_err));
        assert!(stream.next().await.is_none());
        assert_eq!(stats.calls(), 0);
    }
}
