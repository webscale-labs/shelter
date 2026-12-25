//! Caches: a byte-budgeted LRU, and the memoization of project reads.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::Weak;

use bytes::Bytes;
use lru::LruCache;
use parking_lot::Mutex;

use crate::server::error::{ApiError, ApiResult};
use crate::server::storage::ProjectId;

/// An LRU cache that evicts by total size.
pub struct ByteLru<K: Hash + Eq, V = Bytes> {
    inner: Mutex<Inner<K, V>>,
    budget: usize,
}

struct Inner<K: Hash + Eq, V> {
    map: LruCache<K, (V, usize)>,
    total: usize,
}

impl<K: Hash + Eq> ByteLru<K> {
    pub fn insert(&self, key: K, value: Bytes) {
        let size = value.len();
        self.insert_sized(key, value, size);
    }
}

impl<K: Hash + Eq, V: Clone> ByteLru<K, V> {
    pub fn new(budget: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: LruCache::unbounded(),
                total: 0,
            }),
            budget,
        }
    }

    pub fn get(&self, key: &K) -> Option<V> {
        let mut inner = self.inner.lock();
        inner.map.get(key).map(|(value, _)| value.clone())
    }

    /// Keeps `value`, which takes `size` bytes.
    pub fn insert_sized(&self, key: K, value: V, size: usize) {
        if size > self.budget / 4 {
            return; // don't let one huge value flush the cache
        }
        let mut inner = self.inner.lock();
        inner.total += size;
        if let Some((_, old)) = inner.map.put(key, (value, size)) {
            inner.total -= old;
        }
        while inner.total > self.budget {
            let Some((_, (_, evicted))) = inner.map.pop_lru() else {
                break;
            };
            inner.total -= evicted;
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
/// instead of starting its own, also when that is an error. An error is not stored, so the next
/// caller after that runs the read again. The fill's sender lives only in the future that runs the read:
/// when a caller is canceled, its strong reference dies with it, so the next caller finds no
/// running fill and runs the read itself.
pub struct ReadCache {
    stored: ByteLru<ReadKey, ReadEntry>,
    inner: tokio::sync::Mutex<ReadCacheInner>,
}

#[derive(Default)]
struct ReadCacheInner {
    fills: HashMap<ReadKey, Weak<tokio::sync::watch::Sender<Option<Fill>>>>,
}

/// One memoized read: which method of which project with which JSON arguments.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ReadKey {
    pub project: ProjectId,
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

/// How a fill ended, for those who wait for it: the entry it stored, or the error of a read at that
/// operation and generation.
#[derive(Clone)]
enum Fill {
    Stored(ReadEntry),
    Failed(u64, u64, ApiError),
}

impl Fill {
    /// The answer to a caller at `op_seq` of `cache_id`; `None` if the fill was for another one.
    fn answer(self, op_seq: u64, cache_id: u64) -> Option<ApiResult<serde_json::Value>> {
        match self {
            Self::Stored(entry) => entry.at(op_seq, cache_id).then_some(Ok(entry.value)),
            Self::Failed(seq, id, err) => ((seq, id) == (op_seq, cache_id)).then_some(Err(err)),
        }
    }
}

impl ReadEntry {
    fn at(&self, op_seq: u64, cache_id: u64) -> bool {
        self.op_seq == op_seq && self.cache_id == cache_id
    }
}

/// Memory of a stored read besides its value and arguments.
const ENTRY_BYTES: usize = 256;

/// About how much memory `value` takes.
fn size_of_value(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    size_of::<Value>()
        + match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(size_of_value).sum(),
            Value::Object(fields) => (fields.iter())
                .map(|(name, value)| 2 * size_of::<String>() + name.len() + size_of_value(value))
                .sum(),
            Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        }
}

impl ReadCache {
    /// Keeps reads of up to `budget` bytes together.
    pub fn new(budget: usize) -> Self {
        Self {
            stored: ByteLru::new(budget),
            inner: tokio::sync::Mutex::default(),
        }
    }

    /// The stored entry of `key`, if one exists at `op_seq` of `cache_id`.
    fn entry(&self, key: &ReadKey, op_seq: u64, cache_id: u64) -> Option<ReadEntry> {
        self.stored
            .get(key)
            .filter(|entry| entry.at(op_seq, cache_id))
    }

    /// The memoized JSON of the read `key` at the operation `op_seq` of `cache_id`: its stored
    /// entry, or the result of running `read` once for every caller that asks while it runs.
    /// They all get its error too.
    pub async fn once(
        &self,
        key: ReadKey,
        op_seq: u64,
        cache_id: u64,
        read: impl Future<Output = ApiResult<serde_json::Value>>,
    ) -> ApiResult<serde_json::Value> {
        let mut inner = self.inner.lock().await;
        if let Some(entry) = self.entry(&key, op_seq, cache_id) {
            return Ok(entry.value);
        }
        let running = inner.fills.get(&key).and_then(Weak::upgrade);
        if let Some(running) = running {
            drop(inner);
            let mut receive = running.subscribe();
            loop {
                let ended = receive.borrow_and_update().clone();
                if let Some(answer) = ended.and_then(|fill| fill.answer(op_seq, cache_id)) {
                    return answer;
                }
                // A fill for another operation doesn't match; a canceled fill drops its sender,
                // which `changed` reports as an error. Either way, the read runs again below.
                if receive.changed().await.is_err() {
                    break;
                }
            }
            // The fill ended for another operation: the read runs again below, unless it stored
            // an entry this caller can use.
            inner = self.inner.lock().await;
            if let Some(entry) = self.entry(&key, op_seq, cache_id) {
                return Ok(entry.value);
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
        let fill = match &value {
            Ok(value) => Fill::Stored(ReadEntry {
                op_seq,
                cache_id,
                value: value.clone(),
            }),
            Err(err) => Fill::Failed(op_seq, cache_id, err.clone()),
        };
        let mut inner = self.inner.lock().await;
        if inner
            .fills
            .get(&key)
            .and_then(Weak::upgrade)
            .is_some_and(|running| Arc::ptr_eq(&running, &send))
        {
            inner.fills.remove(&key);
            let _ = send.send(Some(fill.clone()));
            if let Fill::Stored(entry) = fill {
                let size = size_of_value(&entry.value) + key.args.len() + ENTRY_BYTES;
                self.stored.insert_sized(key, entry, size);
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
            project: ProjectId::new([0; 16]),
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

    /// One large answer takes the room of many small ones.
    #[tokio::test]
    async fn reads_are_evicted_by_size() {
        let cache = ReadCache::new(100_000);
        let long = "x".repeat(20_000);
        let read = async |method, value: &str| {
            let value = serde_json::json!({ "text": value });
            cache
                .once(key(method), 1, 1, async { Ok(value) })
                .await
                .unwrap()
        };
        read("first", &long).await;
        for method in ["a", "b", "c", "d"] {
            read(method, &long).await;
        }
        assert_eq!(read("first", "again").await["text"], "again");
        assert_eq!(read("d", "again").await["text"], long.as_str());
    }

    /// A read that asks the same cache for another key must not deadlock on its lock: a fill
    /// runs with no guard held.
    #[tokio::test]
    async fn a_read_may_ask_the_cache_again() {
        let cache = ReadCache::new(1 << 20);
        let value = cache
            .once(key("outer"), 1, 1, async {
                let inner = cache
                    .once(key("inner"), 1, 1, async { Ok(serde_json::json!(2)) })
                    .await;
                Ok(serde_json::json!(inner?.as_i64().unwrap() + 1))
            })
            .await;
        assert_eq!(value.unwrap(), serde_json::json!(3));
    }

    /// Concurrent askers of one key run the read once and share its answer.
    #[tokio::test]
    async fn a_running_fill_answers_every_asker() {
        let cache = ReadCache::new(1 << 20);
        let runs = AtomicUsize::new(0);
        let read = async || {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Ok(serde_json::json!("done"))
        };
        let (a, b) = tokio::join!(
            cache.once(key("shared"), 1, 1, read()),
            cache.once(key("shared"), 1, 1, read()),
        );
        assert_eq!(a.unwrap(), serde_json::json!("done"));
        assert_eq!(b.unwrap(), serde_json::json!("done"));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    /// Those who wait for a read that fails get its error, and the next one runs it again.
    #[tokio::test]
    async fn a_failed_fill_answers_those_who_wait() {
        let cache = ReadCache::new(1 << 20);
        let runs = AtomicUsize::new(0);
        let read = async || {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            Err(ApiError::internal("no"))
        };
        let ask = || cache.once(key("shared"), 1, 1, read());
        let (a, b, c) = tokio::join!(ask(), ask(), ask());
        assert!([a, b, c].iter().all(Result::is_err));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(ask().await.is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// An entry answers only at the operation and generation it read.
    #[tokio::test]
    async fn a_later_operation_misses() {
        let cache = ReadCache::new(1 << 20);
        let first = cache
            .once(key("refs"), 1, 1, async { Ok(serde_json::json!("one")) })
            .await;
        assert_eq!(first.unwrap(), serde_json::json!("one"));
        let second = cache
            .once(key("refs"), 2, 1, async { Ok(serde_json::json!("two")) })
            .await;
        assert_eq!(second.unwrap(), serde_json::json!("two"));
        let again = cache.once(key("refs"), 2, 1, async { Err(ApiError::internal("no")) });
        assert_eq!(again.await.unwrap(), serde_json::json!("two"));
    }
}
