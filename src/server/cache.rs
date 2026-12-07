//! Caches: a byte-budgeted LRU, and the memoization of project reads.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::Weak;

use bytes::Bytes;
use lru::LruCache;
use parking_lot::Mutex;

/// An LRU cache of [`Bytes`] values that evicts by total size.
pub struct ByteLru<K: Hash + Eq> {
    inner: Mutex<Inner<K>>,
    budget: usize,
}

struct Inner<K: Hash + Eq> {
    map: LruCache<K, Bytes>,
    total: usize,
}

impl<K: Hash + Eq> ByteLru<K> {
    pub fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: LruCache::unbounded(),
                total: 0,
            }),
            budget,
        }
    }

    pub fn get(&self, key: &K) -> Option<Bytes> {
        self.inner.lock().map.get(key).cloned()
    }

    pub fn insert(&self, key: K, value: Bytes) {
        if value.len() > self.budget / 4 {
            return; // don't let one huge value flush the cache
        }
        let mut inner = self.inner.lock();
        inner.total += value.len();
        if let Some(old) = inner.map.put(key, value) {
            inner.total -= old.len();
        }
        while inner.total > self.budget {
            let Some((_, evicted)) = inner.map.pop_lru() else {
                break;
            };
            inner.total -= evicted.len();
        }
    }
}

/// The memoized reads of a project ([`crate::server::reads`]): their result as the DTO's wire
/// form, keyed by the method, its arguments, and the project operation and generation the read
/// saw.
///
/// A read of a project is deterministic given the operation it snapshots: every mutation that can
/// change its result — a push, an edit, a server merge, a proposal publish, a prune — publishes an
/// operation, so the operation number alone invalidates. The generation covers the project's
/// in-memory state: it moves when the pack set is rebuilt (prune or compaction by another
/// process), so an entry from before never answers again. Both are part of the key, so no
/// invalidation pass runs: a stale entry only takes memory until its eviction.
///
/// One read of each key runs at a time: a caller that finds a running fill awaits its result
/// instead of starting its own. The fill's sender lives only in the future that runs the read:
/// when a caller is canceled, its strong reference dies with it, so the next caller finds no
/// running fill and runs the read itself.
pub struct ReadCache {
    inner: tokio::sync::Mutex<ReadCacheInner>,
    entries: usize,
}

struct ReadCacheInner {
    map: LruCache<ReadKey, ReadEntry>,
    fills: HashMap<ReadKey, std::sync::Weak<tokio::sync::watch::Sender<Option<ReadEntry>>>>,
}

/// One memoized read: which method of which project with which JSON arguments.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ReadKey {
    pub project: crate::server::storage::ProjectId,
    pub method: &'static str,
    pub args: String,
}

/// The answer of one memoized read, at the operation and generation it read.
#[derive(Clone)]
struct ReadEntry {
    op_seq: u64,
    cache_id: u64,
    value: serde_json::Value,
}

impl ReadEntry {
    fn at(&self, op_seq: u64, cache_id: u64) -> bool {
        self.op_seq == op_seq && self.cache_id == cache_id
    }
}

/// The stored entry of `key`, if one exists at `op_seq` of `cache_id`. The caller holds
/// `inner`: lookups of the map need no await.
fn take_entry(
    inner: &mut tokio::sync::MutexGuard<'_, ReadCacheInner>,
    key: &ReadKey,
    op_seq: u64,
    cache_id: u64,
) -> Option<ReadEntry> {
    inner
        .map
        .get(key)
        .filter(|entry| entry.at(op_seq, cache_id))
        .cloned()
}

impl ReadCache {
    /// A cache of at most `entries` reads.
    pub fn new(entries: usize) -> Self {
        Self {
            inner: tokio::sync::Mutex::new(ReadCacheInner {
                map: LruCache::unbounded(),
                fills: HashMap::new(),
            }),
            entries,
        }
    }

    /// The memoized JSON of the read `key` at the operation `op_seq` of `cache_id`: its stored
    /// entry, or the result of running `read` once for every caller that asks while it runs.
    /// `read` answers `None` for a result to give the caller directly rather than memoize, such
    /// as an error the caller rethrows.
    pub async fn once(
        &self,
        key: ReadKey,
        op_seq: u64,
        cache_id: u64,
        read: impl Future<Output = Option<serde_json::Value>>,
    ) -> Option<serde_json::Value> {
        let mut inner = self.inner.lock().await;
        if let Some(entry) = take_entry(&mut inner, &key, op_seq, cache_id) {
            return Some(entry.value);
        }
        let running = inner.fills.get(&key).and_then(Weak::upgrade);
        if let Some(running) = running {
            drop(inner);
            let mut receive = running.subscribe();
            loop {
                if let Some(entry) = receive
                    .borrow_and_update()
                    .clone()
                    .filter(|entry| entry.at(op_seq, cache_id))
                {
                    return Some(entry.value);
                }
                // A fill that ends without an entry for this operation sends `None`, which the
                // borrow above does not match; a canceled fill drops its sender, which `changed`
                // reports as an error. Either way, the read runs again below.
                if receive.changed().await.is_err() {
                    break;
                }
            }
            // The fill ended for another operation: the read runs again below, unless it stored
            // an entry this caller can use.
            inner = self.inner.lock().await;
            if let Some(entry) = take_entry(&mut inner, &key, op_seq, cache_id) {
                return Some(entry.value);
            }
        }
        // The fill is recorded under the guard this caller holds, so no second caller can start
        // the same read in between; the guard must then go, because `read` itself may ask this
        // cache for another key.
        let (send, _receive) = tokio::sync::watch::channel(None);
        let send = Arc::new(send);
        inner.fills.insert(key.clone(), Arc::downgrade(&send));
        drop(inner);
        let value = read.await;
        let stored = value.clone().map(|value| ReadEntry {
            op_seq,
            cache_id,
            value,
        });
        let mut inner = self.inner.lock().await;
        if inner
            .fills
            .get(&key)
            .and_then(Weak::upgrade)
            .is_some_and(|running| Arc::ptr_eq(&running, &send))
        {
            inner.fills.remove(&key);
            let _ = send.send(stored.clone());
            if let Some(entry) = stored {
                inner.map.put(key, entry);
                while inner.map.len() > self.entries {
                    inner.map.pop_lru();
                }
            }
        }
        value
    }
}
#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use super::*;

    fn key(method: &'static str) -> ReadKey {
        ReadKey {
            project: crate::server::storage::ProjectId::new([0; 16]),
            method,
            args: String::new(),
        }
    }

    #[test]
    fn evicts_by_size() {
        let cache = ByteLru::new(100);
        cache.insert(1, Bytes::from(vec![0; 20]));
        cache.insert(2, Bytes::from(vec![0; 20]));
        cache.insert(3, Bytes::from(vec![0; 20]));
        assert!(cache.get(&1).is_some()); // 1 is now most recently used
        cache.insert(4, Bytes::from(vec![0; 20]));
        cache.insert(5, Bytes::from(vec![0; 20]));
        cache.insert(6, Bytes::from(vec![0; 20]));
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&2).is_none());
        cache.insert(7, Bytes::from(vec![0; 99])); // too large, ignored
        assert!(cache.get(&7).is_none());
    }

    /// A read that asks the same cache for another key must not deadlock on its lock: a fill
    /// runs with no guard held.
    #[tokio::test]
    async fn a_read_may_ask_the_cache_again() {
        let cache = ReadCache::new(8);
        let value = cache
            .once(key("outer"), 1, 1, async {
                let inner = cache
                    .once(key("inner"), 1, 1, async { Some(serde_json::json!(2)) })
                    .await;
                Some(serde_json::json!(inner.unwrap().as_i64().unwrap() + 1))
            })
            .await;
        assert_eq!(value, Some(serde_json::json!(3)));
    }

    /// Concurrent askers of one key run the read once and share its answer.
    #[tokio::test]
    async fn a_running_fill_answers_every_asker() {
        let cache = ReadCache::new(8);
        let runs = AtomicUsize::new(0);
        let read = async || {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Some(serde_json::json!("done"))
        };
        let (a, b) = tokio::join!(
            cache.once(key("shared"), 1, 1, read()),
            cache.once(key("shared"), 1, 1, read()),
        );
        assert_eq!(a, Some(serde_json::json!("done")));
        assert_eq!(b, Some(serde_json::json!("done")));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// An entry answers only at the operation and generation it read.
    #[tokio::test]
    async fn a_later_operation_misses() {
        let cache = ReadCache::new(8);
        let first = cache
            .once(key("refs"), 1, 1, async { Some(serde_json::json!("one")) })
            .await;
        assert_eq!(first, Some(serde_json::json!("one")));
        let second = cache
            .once(key("refs"), 2, 1, async { Some(serde_json::json!("two")) })
            .await;
        assert_eq!(second, Some(serde_json::json!("two")));
        let again = cache.once(key("refs"), 2, 1, async { None }).await;
        assert_eq!(again, Some(serde_json::json!("two")));
    }
}
