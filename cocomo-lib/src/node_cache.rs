// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Shared atomic node ID cache used by all filesystem providers.
//!
//! The cache keeps the node map, the path → ID reverse map, and the ID
//! counter behind a single lock, so checking, allocating, and inserting a
//! node happen atomically. Deleted nodes are tombstoned in place rather than
//! removed from the node map, which keeps stale identifiers addressable.

use std::{
    collections::HashMap,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
};

use parking_lot::RwLock;

use crate::node::Node;

#[derive(Debug)]
struct CacheInner {
    /// Node ID → node.
    nodes: HashMap<u64, Arc<Node>>,
    /// Reverse lookup: absolute path → node ID.
    path_to_id: HashMap<PathBuf, u64>,
    /// Monotonically increasing counter for node ID generation.
    next_id: u64,
}

impl CacheInner {
    fn new() -> Self {
        Self {
            nodes: HashMap::new(),
            path_to_id: HashMap::new(),
            next_id: 1,
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }
}

/// Atomic node ID cache shared by all providers.
#[derive(Debug)]
pub(crate) struct NodeCache {
    inner: RwLock<CacheInner>,
}

impl Default for NodeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for NodeCache {
    fn clone(&self) -> Self {
        let inner = self.inner.read();
        Self {
            inner: RwLock::new(CacheInner {
                nodes: inner.nodes.clone(),
                path_to_id: inner.path_to_id.clone(),
                next_id: inner.next_id,
            }),
        }
    }
}

impl NodeCache {
    /// Create an empty cache.
    pub(crate) fn new() -> Self {
        Self {
            inner: RwLock::new(CacheInner::new()),
        }
    }

    /// Cache `node` under its path and return its ID. If the path is already
    /// cached, return the existing ID without replacing the stored node.
    pub(crate) fn cache_node(&self, node: Node) -> u64 {
        let path = node.path().to_path_buf();
        let mut inner = self.inner.write();
        if let Some(&id) = inner.path_to_id.get(&path) {
            return id;
        }
        let id = inner.alloc_id();
        inner.nodes.insert(id, Arc::new(node));
        inner.path_to_id.insert(path, id);
        id
    }

    /// Cache `node` under its path and return its ID, replacing the stored
    /// node when the path is already known.
    pub(crate) fn upsert_node(&self, node: Node) -> u64 {
        let path = node.path().to_path_buf();
        let mut inner = self.inner.write();
        if let Some(&id) = inner.path_to_id.get(&path) {
            inner.nodes.insert(id, Arc::new(node));
            return id;
        }
        let id = inner.alloc_id();
        inner.nodes.insert(id, Arc::new(node));
        inner.path_to_id.insert(path, id);
        id
    }

    /// Lookup a node ID from a path.
    pub(crate) fn lookup_path(&self, path: &Path) -> Option<u64> {
        self.inner.read().path_to_id.get(path).copied()
    }

    /// Resolve the parent directory ID for a node path, if cached.
    pub(crate) fn resolve_parent_id(&self, path: &Path) -> Option<u64> {
        let inner = self.inner.read();
        path.parent().and_then(|p| inner.path_to_id.get(p).copied())
    }

    /// Return the node for `id`, if cached.
    pub(crate) fn get(&self, id: u64) -> Option<Arc<Node>> {
        self.inner.read().nodes.get(&id).cloned()
    }

    /// Return the number of cached nodes, including tombstoned ones.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner.read().nodes.len()
    }

    /// Mutate the cached node for `id`. Returns `false` if `id` is not
    /// cached. Clones the inner node when the arc is shared.
    pub(crate) fn modify(
        &self,
        id: u64,
        f: impl FnOnce(&mut Node),
    ) -> bool {
        let mut inner = self.inner.write();
        let Some(arc) = inner.nodes.get_mut(&id) else {
            return false;
        };
        f(Arc::make_mut(arc));
        true
    }

    /// Tombstone the node for `id`. Returns `false` if `id` is not cached.
    pub(crate) fn tombstone(&self, id: u64) -> bool {
        self.modify(id, Node::set_deleted)
    }

    /// Tombstone the cached node for `path`, if one exists.
    pub(crate) fn tombstone_path(&self, path: &Path) -> bool {
        let mut inner = self.inner.write();
        let Some(&id) = inner.path_to_id.get(path) else {
            return false;
        };
        let Some(arc) = inner.nodes.get_mut(&id) else {
            return false;
        };
        Arc::make_mut(arc).set_deleted();
        true
    }

    /// Remove the path → ID mapping for `path`, returning the removed ID.
    pub(crate) fn remove_path(&self, path: &Path) -> Option<u64> {
        self.inner.write().path_to_id.remove(path)
    }

    /// Tombstone and remove the cache entries for `path` and all its
    /// descendants. Prefix matching is component-aware, so `/a/foobar` is
    /// not treated as a descendant of `/a/foo`. Returns the IDs removed.
    pub(crate) fn remove_subtree(&self, path: &Path) -> Vec<u64> {
        let mut inner = self.inner.write();
        let victims: Vec<u64> = inner
            .path_to_id
            .iter()
            .filter(|(p, _)| p.as_path() == path || p.starts_with(path))
            .map(|(_, &id)| id)
            .collect();
        for victim in &victims {
            if let Some(arc) = inner.nodes.get_mut(victim) {
                Arc::make_mut(arc).set_deleted();
            }
        }
        inner
            .path_to_id
            .retain(|p, _| !(p.as_path() == path || p.starts_with(path)));
        victims
    }

    /// Re-key a single renamed node from `old` to `new` under `id`, updating
    /// its stored name and path as well.
    pub(crate) fn rename_path(&self, old: &Path, new: &Path, id: u64) {
        let mut inner = self.inner.write();
        inner.path_to_id.remove(old);
        inner.path_to_id.insert(new.to_path_buf(), id);
        if let Some(arc) = inner.nodes.get_mut(&id) {
            let node = Arc::make_mut(arc);
            node.set_name(
                new.file_name().map(OsStr::to_owned).unwrap_or_default(),
            );
            node.set_path(new.to_path_buf());
        }
    }

    /// Re-key cached nodes moved from `old_prefix` to `new_prefix`: update
    /// their stored paths and names and clear resolved child lists of cached
    /// directories under either prefix so a re-listing observes the move.
    pub(crate) fn rekey_prefix(&self, old_prefix: &Path, new_prefix: &Path) {
        let mut inner = self.inner.write();
        let stale_children: Vec<u64> = inner
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.kind().is_directory()
                    && (node.path().starts_with(old_prefix)
                        || node.path().starts_with(new_prefix))
                    && node
                        .kind()
                        .children()
                        .is_some_and(|names| !names.is_empty())
            })
            .map(|(id, _)| *id)
            .collect();
        for id in stale_children {
            if let Some(arc) = inner.nodes.get_mut(&id) {
                Arc::make_mut(arc).set_children(Vec::new());
            }
        }
        let rekeyed: Vec<(PathBuf, u64)> = inner
            .path_to_id
            .iter()
            .filter(|(path, _)| path.starts_with(old_prefix))
            .map(|(path, &id)| (path.clone(), id))
            .collect();
        for (old_path, id) in rekeyed {
            let Ok(rel) = old_path.strip_prefix(old_prefix) else {
                continue;
            };
            let new_path = if rel.as_os_str().is_empty() {
                new_prefix.to_path_buf()
            } else {
                new_prefix.join(rel)
            };
            inner.path_to_id.remove(&old_path);
            inner.path_to_id.insert(new_path.clone(), id);
            if let Some(arc) = inner.nodes.get_mut(&id) {
                let node = Arc::make_mut(arc);
                node.set_name(
                    new_path
                        .file_name()
                        .map(OsStr::to_owned)
                        .unwrap_or_default(),
                );
                node.set_path(new_path);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Barrier,
        thread,
    };

    use chrono::{DateTime, Utc};

    use super::*;
    use crate::meta::Metadata;

    fn file_node(path: &str, size: u64) -> Node {
        let path = PathBuf::from(path);
        Node::file(
            path.file_name().map(OsStr::to_owned).unwrap_or_default(),
            path,
            Metadata::file(size, DateTime::<Utc>::default()),
        )
    }

    #[test]
    fn concurrent_cache_node_returns_single_id() {
        const THREADS: usize = 8;
        const ROUNDS: usize = 500;

        let cache = NodeCache::new();
        let barrier = Barrier::new(THREADS);
        let results: Vec<Vec<u64>> = thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|tid| {
                    let cache = &cache;
                    let barrier = &barrier;
                    scope.spawn(move || {
                        let mut ids = Vec::with_capacity(ROUNDS);
                        for round in 0..ROUNDS {
                            let path = format!("/race/f{round}");
                            barrier.wait();
                            let node = file_node(&path, tid as u64);
                            ids.push(cache.cache_node(node));
                        }
                        ids
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        for round in 0..ROUNDS {
            let first = results[0][round];
            assert!(results.iter().all(|ids| ids[round] == first));
            let path = PathBuf::from(format!("/race/f{round}"));
            assert_eq!(cache.lookup_path(&path), Some(first));
        }
        let inner = cache.inner.read();
        assert_eq!(inner.nodes.len(), ROUNDS);
        assert_eq!(inner.path_to_id.len(), ROUNDS);
    }

    #[test]
    fn cache_node_does_not_replace_existing_node() {
        let cache = NodeCache::new();
        let id1 = cache.cache_node(file_node("/a", 1));
        let id2 = cache.cache_node(file_node("/a", 2));
        assert_eq!(id1, id2);
        assert_eq!(cache.get(id1).unwrap().metadata().size, 1);
        assert_eq!(cache.inner.read().nodes.len(), 1);
    }

    #[test]
    fn upsert_node_replaces_existing_node() {
        let cache = NodeCache::new();
        let id1 = cache.cache_node(file_node("/a", 1));
        let id2 = cache.upsert_node(file_node("/a", 2));
        assert_eq!(id1, id2);
        assert_eq!(cache.get(id1).unwrap().metadata().size, 2);
        assert_eq!(cache.inner.read().nodes.len(), 1);
    }

    #[test]
    fn tombstone_keeps_node_addressable() {
        let cache = NodeCache::new();
        let id = cache.cache_node(file_node("/a", 1));
        assert!(cache.modify(id, |node| node.set_deleted()));
        let node = cache.get(id).unwrap();
        assert!(node.is_deleted());
        assert_eq!(cache.lookup_path(Path::new("/a")), Some(id));
        assert!(!cache.tombstone(id + 1));
    }

    #[test]
    fn tombstone_path_marks_cached_node_deleted() {
        let cache = NodeCache::new();
        let id = cache.cache_node(file_node("/a", 1));
        assert!(cache.tombstone_path(Path::new("/a")));
        assert!(cache.get(id).unwrap().is_deleted());
        assert!(!cache.tombstone_path(Path::new("/missing")));
    }

    #[test]
    fn remove_path_drops_reverse_mapping() {
        let cache = NodeCache::new();
        let id = cache.cache_node(file_node("/a", 1));
        assert_eq!(cache.remove_path(Path::new("/a")), Some(id));
        assert_eq!(cache.lookup_path(Path::new("/a")), None);
        assert!(cache.get(id).is_some());
    }

    #[test]
    fn remove_subtree_tombstones_only_descendants() {
        let cache = NodeCache::new();
        let a = cache.cache_node(Node::directory(
            "a".into(),
            PathBuf::from("/a"),
            Metadata::dir(DateTime::<Utc>::default()),
        ));
        let ab = cache.cache_node(file_node("/a/b", 1));
        let sibling = cache.cache_node(file_node("/ab", 2));
        cache.remove_subtree(Path::new("/a"));

        assert!(cache.get(a).unwrap().is_deleted());
        assert!(cache.get(ab).unwrap().is_deleted());
        assert_eq!(cache.lookup_path(Path::new("/a")), None);
        assert_eq!(cache.lookup_path(Path::new("/a/b")), None);
        assert!(!cache.get(sibling).unwrap().is_deleted());
        assert_eq!(cache.lookup_path(Path::new("/ab")), Some(sibling));
    }

    #[test]
    fn rename_path_rekeys_node() {
        let cache = NodeCache::new();
        let id = cache.cache_node(file_node("/a", 1));
        cache.rename_path(Path::new("/a"), Path::new("/b"), id);
        assert_eq!(cache.lookup_path(Path::new("/a")), None);
        assert_eq!(cache.lookup_path(Path::new("/b")), Some(id));
        let node = cache.get(id).unwrap();
        assert_eq!(node.path(), Path::new("/b"));
        assert_eq!(node.name(), OsStr::new("b"));
    }

    #[test]
    fn rekey_prefix_moves_subtree_and_clears_children() {
        let cache = NodeCache::new();
        let mut dir = Node::directory(
            "src".into(),
            PathBuf::from("/src"),
            Metadata::dir(DateTime::<Utc>::default()),
        );
        dir.set_children(vec!["child".into()]);
        let dir_id = cache.cache_node(dir);
        let child_id = cache.cache_node(file_node("/src/child", 1));
        let other_id = cache.cache_node(file_node("/srcx", 2));

        cache.rekey_prefix(Path::new("/src"), Path::new("/dst"));

        assert_eq!(cache.lookup_path(Path::new("/src")), None);
        assert_eq!(cache.lookup_path(Path::new("/src/child")), None);
        assert_eq!(cache.lookup_path(Path::new("/dst")), Some(dir_id));
        assert_eq!(
            cache.lookup_path(Path::new("/dst/child")),
            Some(child_id)
        );
        let dir_node = cache.get(dir_id).unwrap();
        assert_eq!(dir_node.path(), Path::new("/dst"));
        assert_eq!(dir_node.name(), OsStr::new("dst"));
        assert!(dir_node.kind().children().unwrap().is_empty());
        let child = cache.get(child_id).unwrap();
        assert_eq!(child.path(), Path::new("/dst/child"));
        assert_eq!(cache.lookup_path(Path::new("/srcx")), Some(other_id));
        assert_eq!(cache.get(other_id).unwrap().path(), Path::new("/srcx"));
    }

    #[test]
    fn clone_is_an_independent_snapshot() {
        let cache = NodeCache::new();
        let id = cache.cache_node(file_node("/a", 1));
        let clone = cache.clone();

        assert!(cache.modify(id, |node| node.set_deleted()));
        let cloned_node = clone.get(id).unwrap();
        assert!(!cloned_node.is_deleted());
        assert_eq!(cloned_node.metadata().size, 1);

        clone.cache_node(file_node("/b", 2));
        assert_eq!(cache.lookup_path(Path::new("/b")), None);
        assert!(clone.lookup_path(Path::new("/b")).is_some());
    }
}
