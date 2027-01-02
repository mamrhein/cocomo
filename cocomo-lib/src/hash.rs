// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Content hashing and caching.
//!
//! Files are identified for equality by a `(size, mtime, hash)` triple.
//! Hashes are computed with `blake3` (fast, parallel). Streaming
//! `Hasher::update()` is used for large files to avoid loading entire files
//! into memory.
//!
//! An in-memory `ContentCache` stores recent hashes so repeated scans avoid
//! re-reading. The cache uses LRU eviction with a configurable max size and
//! TTL to bound memory usage.

use std::{
    hash::{Hash, Hasher as StdHasher},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use blake3::Hash as Blake3Hash;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use parking_lot::Mutex;

use crate::{
    error::FsOperation, fs::NodeFileSystem, identity::FileId, meta::Metadata,
    node::Node,
};

/// The triple used to identify file content for equality checks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContentId {
    /// File size in bytes.
    pub size: u64,
    /// Last modification time.
    pub modified: DateTime<Utc>,
    /// Blake3 content hash (hex-encoded).
    pub hash: String,
}

impl ContentId {
    /// Build a `ContentId` from metadata and a pre-computed hash string.
    pub fn new(size: u64, modified: DateTime<Utc>, hash: String) -> Self {
        Self {
            size,
            modified,
            hash,
        }
    }

    /// Build a `ContentId` from metadata and a raw blake3 hash.
    pub fn from_blake3(meta: &Metadata, hash: &Blake3Hash) -> Self {
        Self {
            size: meta.size,
            modified: meta.modified,
            hash: hash.to_hex().to_string(),
        }
    }
}

impl Hash for ContentId {
    fn hash<H: StdHasher>(&self, state: &mut H) {
        self.size.hash(state);
        self.modified.hash(state);
        self.hash.hash(state);
    }
}

/// Compute the blake3 hash of file content by reading it through a
/// node-based `NodeFileSystem` provider in a streaming fashion.
///
/// This uses a [`FileId`] instead of a path, avoiding TOCTOU races. The
/// caller is responsible for caching the result if needed.
pub async fn hash_file_node<N>(
    fs: &N,
    file_id: FileId<N::Nid>,
    node: &Node,
) -> crate::error::Result<Blake3Hash>
where
    N: NodeFileSystem,
{
    let mut hasher = blake3::Hasher::new();
    let mut stream = fs.read_stream_node(file_id, None).await?;
    use futures::StreamExt;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| crate::error::FsError::Io {
            operation: FsOperation::Read,
            path: node.path().to_path_buf(),
            message: format!("stream error: {e}"),
        })?;
        hasher.update(&chunk);
    }
    Ok(hasher.finalize())
}

/// Compute the blake3 hash and store it on the node.
///
/// Convenience wrapper around [`hash_file_node`] that also calls
/// [`NodeFileSystem::set_node_hash`] so the result is cached on the
/// provider for subsequent lookups.
pub async fn hash_and_cache_node<N>(
    fs: &N,
    node_id: crate::identity::NodeId<N::Nid>,
    file_id: FileId<N::Nid>,
    node: &Node,
) -> crate::error::Result<Blake3Hash>
where
    N: NodeFileSystem,
{
    let hash = hash_file_node(fs, file_id, node).await?;
    fs.set_node_hash(node_id, hash.to_hex().to_string())?;
    Ok(hash)
}

/// Compute the blake3 hash of in-memory data.
pub fn hash_bytes(data: &[u8]) -> Blake3Hash {
    blake3::hash(data)
}

/// A cached `ContentId` entry with metadata for LRU eviction and TTL.
struct CacheEntry {
    content_id: ContentId,
    last_access: Instant,
}

/// Configuration for the content cache.
#[derive(Clone, Debug)]
pub struct ContentCacheConfig {
    /// Maximum number of entries before LRU eviction kicks in.
    pub max_entries: usize,
    /// Time-to-live for cache entries. Entries older than this are evicted.
    pub ttl_secs: u64,
}

impl Default for ContentCacheConfig {
    fn default() -> Self {
        Self {
            max_entries: 4096,
            ttl_secs: 300, // 5 minutes
        }
    }
}

/// A unique cache key combining a provider label with a file path.
///
/// Uses `(String, PathBuf)` rather than a string concatenation to avoid
/// collisions from `Path::display()` lossy encoding and separator ambiguity.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct CacheKey {
    label: String,
    path: PathBuf,
}

impl CacheKey {
    fn new(label: &str, path: &Path) -> Self {
        Self {
            label: label.to_string(),
            path: path.to_path_buf(),
        }
    }
}

/// In-memory LRU cache for file content hashes.
///
/// Stores recent `(size, mtime, hash)` triples keyed by `(path,
/// provider_label)` so repeated scans avoid re-reading files. Cache entries
/// are invalidated on write operations and by a configurable TTL.
pub struct ContentCache {
    inner: Mutex<ContentCacheInner>,
    config: ContentCacheConfig,
}

struct ContentCacheInner {
    /// Entries ordered by last access time, least recently used first. The
    /// insertion order is monotonic in `last_access`, so expired entries
    /// always form a prefix.
    entries: IndexMap<CacheKey, CacheEntry>,
}

impl ContentCache {
    /// Create a new cache with the given configuration.
    pub fn new(config: ContentCacheConfig) -> Self {
        Self {
            inner: Mutex::new(ContentCacheInner {
                entries: IndexMap::new(),
            }),
            config,
        }
    }

    /// Create a new cache with default configuration.
    pub fn default_config() -> Self {
        Self::new(ContentCacheConfig::default())
    }

    /// Build the cache key from provider label and file path.
    fn cache_key(label: &str, path: &Path) -> CacheKey {
        CacheKey::new(label, path)
    }

    /// Look up a cached `ContentId` for the given provider and path.
    /// Returns `None` if the entry is missing or expired.
    pub fn get(&self, label: &str, path: &Path) -> Option<ContentId> {
        let key = Self::cache_key(label, path);
        let now = Instant::now();
        let ttl = Duration::from_secs(self.config.ttl_secs);

        let mut inner = self.inner.lock();
        let idx = inner.entries.get_index_of(&key)?;
        if now.duration_since(inner.entries[idx].last_access) > ttl {
            // Entry expired — evict it. Expired entries form a prefix, so
            // this entry is the oldest remaining one.
            inner.entries.shift_remove_index(idx);
            return None;
        }
        let content_id = inner.entries[idx].content_id.clone();
        inner.entries[idx].last_access = now;
        let last = inner.entries.len() - 1;
        inner.entries.move_index(idx, last);
        Some(content_id)
    }

    /// Insert a `ContentId` into the cache, evicting LRU entries if full.
    pub fn insert(&self, label: &str, path: &Path, content_id: ContentId) {
        let key = Self::cache_key(label, path);
        let now = Instant::now();
        let ttl = Duration::from_secs(self.config.ttl_secs);

        let mut inner = self.inner.lock();

        // Evict the expired prefix. Because entries are ordered by
        // `last_access`, expired entries are contiguous at the front.
        let expired_count = inner
            .entries
            .values()
            .take_while(|entry| now.duration_since(entry.last_access) > ttl)
            .count();
        if expired_count > 0 {
            inner.entries.drain(..expired_count);
        }

        // Update an existing entry in place without evicting anything.
        if let Some(idx) = inner.entries.get_index_of(&key) {
            let entry = &mut inner.entries[idx];
            entry.content_id = content_id;
            entry.last_access = now;
            let last = inner.entries.len() - 1;
            inner.entries.move_index(idx, last);
            return;
        }

        if self.config.max_entries == 0 {
            return;
        }

        // If still full, evict LRU entries from the front.
        while inner.entries.len() >= self.config.max_entries {
            inner.entries.shift_remove_index(0);
        }

        inner.entries.insert(
            key,
            CacheEntry {
                content_id,
                last_access: now,
            },
        );
    }

    /// Remove a specific entry from the cache. Used to invalidate after
    /// write operations.
    pub fn invalidate(&self, label: &str, path: &Path) {
        let key = Self::cache_key(label, path);
        let mut inner = self.inner.lock();
        let _ = inner.entries.shift_remove(&key);
    }

    /// Clear all cached entries.
    pub fn clear(&self) {
        self.inner.lock().entries.clear();
    }

    /// Return the number of entries currently in the cache.
    pub fn len(&self) -> usize {
        self.inner.lock().entries.len()
    }

    /// Return `true` if the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;

    use super::*;

    #[test]
    fn hash_bytes_deterministic() {
        let h1 = hash_bytes(b"hello");
        let h2 = hash_bytes(b"hello");
        assert_eq!(h1, h2);
    }

    #[test]
    fn hash_bytes_different_content() {
        let h1 = hash_bytes(b"hello");
        let h2 = hash_bytes(b"world");
        assert_ne!(h1, h2);
    }

    #[test]
    fn content_id_equality() {
        let now = Utc::now();
        let a = ContentId::new(100, now, "abc123".to_string());
        let b = ContentId::new(100, now, "abc123".to_string());
        assert_eq!(a, b);
    }

    #[test]
    fn content_id_hash_trait() {
        let now = Utc::now();
        let a = ContentId::new(100, now, "abc123".to_string());
        let b = ContentId::new(100, now, "abc123".to_string());
        assert_eq!(hash_for(&a), hash_for(&b));
    }

    fn hash_for<T: Hash>(t: &T) -> u64 {
        let mut h = DefaultHasher::new();
        t.hash(&mut h);
        h.finish()
    }

    #[test]
    fn cache_insert_and_get() {
        let cache = ContentCache::default_config();
        let path = Path::new("/tmp/test.txt");
        let cid = ContentId::new(42, Utc::now(), "xyz".to_string());
        cache.insert("local", path, cid.clone());
        assert_eq!(cache.get("local", path), Some(cid));
    }

    #[test]
    fn cache_miss_different_provider() {
        let cache = ContentCache::default_config();
        let path = Path::new("/tmp/test.txt");
        let cid = ContentId::new(42, Utc::now(), "xyz".to_string());
        cache.insert("local", path, cid);
        assert!(cache.get("remote", path).is_none());
    }

    #[test]
    fn cache_invalidate() {
        let cache = ContentCache::default_config();
        let path = Path::new("/tmp/test.txt");
        let cid = ContentId::new(42, Utc::now(), "xyz".to_string());
        cache.insert("local", path, cid);
        cache.invalidate("local", path);
        assert!(cache.get("local", path).is_none());
    }

    #[test]
    fn cache_clear() {
        let cache = ContentCache::default_config();
        cache.insert(
            "local",
            Path::new("/a"),
            ContentId::new(1, Utc::now(), "h".to_string()),
        );
        cache.insert(
            "local",
            Path::new("/b"),
            ContentId::new(2, Utc::now(), "h".to_string()),
        );
        assert_eq!(cache.len(), 2);
        cache.clear();
        assert!(cache.is_empty());
    }

    #[test]
    fn cache_lru_eviction() {
        let config = ContentCacheConfig {
            max_entries: 2,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        cache.insert(
            "l",
            Path::new("/a"),
            ContentId::new(1, Utc::now(), "h".to_string()),
        );
        cache.insert(
            "l",
            Path::new("/b"),
            ContentId::new(2, Utc::now(), "h".to_string()),
        );
        // Inserting a third entry should evict /a (LRU).
        cache.insert(
            "l",
            Path::new("/c"),
            ContentId::new(3, Utc::now(), "h".to_string()),
        );
        assert!(cache.get("l", Path::new("/a")).is_none());
        assert!(cache.get("l", Path::new("/b")).is_some());
        assert!(cache.get("l", Path::new("/c")).is_some());
    }

    fn cid(tag: &str) -> ContentId {
        ContentId::new(1, Utc::now(), tag.to_string())
    }

    #[test]
    fn cache_lru_get_promotes_entry() {
        let config = ContentCacheConfig {
            max_entries: 2,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        cache.insert("l", Path::new("/b"), cid("b"));

        // Accessing /a moves it to MRU, so /b becomes the eviction candidate.
        assert!(cache.get("l", Path::new("/a")).is_some());
        cache.insert("l", Path::new("/c"), cid("c"));

        assert!(cache.get("l", Path::new("/a")).is_some());
        assert!(cache.get("l", Path::new("/b")).is_none());
        assert!(cache.get("l", Path::new("/c")).is_some());
    }

    #[test]
    fn cache_update_existing_does_not_evict() {
        let config = ContentCacheConfig {
            max_entries: 2,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        let cid_b = cid("b");
        cache.insert("l", Path::new("/a"), cid("a"));
        cache.insert("l", Path::new("/b"), cid_b.clone());

        let updated = ContentId::new(99, Utc::now(), "new".to_string());
        cache.insert("l", Path::new("/a"), updated.clone());
        assert_eq!(cache.len(), 2);

        // Updating /a refreshes its access time without evicting /b.
        assert_eq!(cache.get("l", Path::new("/b")), Some(cid_b));
        assert_eq!(cache.get("l", Path::new("/a")), Some(updated));
        cache.insert("l", Path::new("/c"), cid("c"));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("l", Path::new("/a")).is_some());
        assert!(cache.get("l", Path::new("/b")).is_none());
        assert!(cache.get("l", Path::new("/c")).is_some());
    }

    #[test]
    fn cache_ttl_expiry_on_get() {
        let config = ContentCacheConfig {
            max_entries: 10,
            ttl_secs: 0,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        std::thread::sleep(Duration::from_millis(1));
        assert!(cache.get("l", Path::new("/a")).is_none());
        assert!(cache.is_empty());
    }

    #[test]
    fn cache_ttl_expired_prefix_drained_on_insert() {
        let config = ContentCacheConfig {
            max_entries: 10,
            ttl_secs: 0,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        std::thread::sleep(Duration::from_millis(1));
        cache.insert("l", Path::new("/b"), cid("b"));
        // The expired /a was drained by the insert; only /b remains.
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn cache_max_entries_zero_stays_empty() {
        let config = ContentCacheConfig {
            max_entries: 0,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        assert!(cache.is_empty());
        assert!(cache.get("l", Path::new("/a")).is_none());
    }

    #[test]
    fn cache_invalidate_preserves_order() {
        let config = ContentCacheConfig {
            max_entries: 3,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        cache.insert("l", Path::new("/b"), cid("b"));
        cache.insert("l", Path::new("/c"), cid("c"));
        cache.invalidate("l", Path::new("/b"));
        assert_eq!(cache.len(), 2);

        // The remaining order is [/a, /c]; filling up keeps all three, and
        // inserting /e then evicts the oldest entry /a.
        cache.insert("l", Path::new("/d"), cid("d"));
        assert_eq!(cache.len(), 3);
        assert!(cache.get("l", Path::new("/a")).is_some());
        assert!(cache.get("l", Path::new("/c")).is_some());
        assert!(cache.get("l", Path::new("/d")).is_some());
        cache.insert("l", Path::new("/e"), cid("e"));
        assert_eq!(cache.len(), 3);
        assert!(cache.get("l", Path::new("/a")).is_none());
        assert!(cache.get("l", Path::new("/b")).is_none());
        assert!(cache.get("l", Path::new("/c")).is_some());
        assert!(cache.get("l", Path::new("/d")).is_some());
        assert!(cache.get("l", Path::new("/e")).is_some());
    }

    #[test]
    fn cache_clear_resets_ordering() {
        let config = ContentCacheConfig {
            max_entries: 2,
            ttl_secs: 300,
        };
        let cache = ContentCache::new(config);
        cache.insert("l", Path::new("/a"), cid("a"));
        cache.insert("l", Path::new("/b"), cid("b"));
        cache.clear();
        assert!(cache.is_empty());

        // After clear the cache starts fresh; two inserts fit without
        // eviction.
        cache.insert("l", Path::new("/x"), cid("x"));
        cache.insert("l", Path::new("/y"), cid("y"));
        assert_eq!(cache.len(), 2);
        assert!(cache.get("l", Path::new("/x")).is_some());
        assert!(cache.get("l", Path::new("/y")).is_some());
    }

    #[test]
    fn from_blake3() {
        let meta = crate::meta::Metadata::file(100, Utc::now());
        let h = hash_bytes(b"test data");
        let cid = ContentId::from_blake3(&meta, &h);
        assert_eq!(cid.size, 100);
        assert_eq!(cid.modified, meta.modified);
    }

    #[test]
    fn cache_key_no_collision_with_separator_in_path() {
        // A path containing "::" should not collide with the label separator.
        let cache = ContentCache::default_config();
        let cid_a = ContentId::new(1, Utc::now(), "a".to_string());
        let cid_b = ContentId::new(2, Utc::now(), "b".to_string());

        cache.insert("local", Path::new("a/b::c"), cid_a.clone());
        cache.insert("local", Path::new("a/b::c/d"), cid_b.clone());

        assert_eq!(cache.get("local", Path::new("a/b::c")), Some(cid_a));
        assert_eq!(cache.get("local", Path::new("a/b::c/d")), Some(cid_b));
    }
}
