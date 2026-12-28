//! Caches: a byte-budgeted LRU, and the memoization of project reads.

use std::collections::HashMap;
use std::future::Future;
use std::hash::Hash;

use bytes::Bytes;
use lru::LruCache;
use parking_lot::Mutex;
use tokio::sync::watch;

use crate::server::error::ApiResult;
use crate::server::storage::ProjectId;
use crate::server::visitors;

/// Bytes that an entry of a [`ByteLru`] takes besides its value. Without them, a cache of values of
/// a few bytes would take many times its budget.
const ENTRY: usize = 256;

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
    /// The size of the largest value that a cache with `budget` keeps: a huge one must not evict all
    /// others.
    pub fn largest(budget: usize) -> usize {
        budget / 4
    }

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

    /// Keeps `value`, which takes `size` bytes, unless it is larger than [`ByteLru::largest`].
    pub fn insert_sized(&self, key: K, value: V, size: usize) {
        if size > ByteLru::<K>::largest(self.budget) {
            return;
        }
        let size = size + ENTRY;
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

    #[cfg(test)]
    pub fn update(&self, change: impl Fn(&mut V)) {
        for (_, (value, _)) in self.inner.lock().map.iter_mut() {
            change(value);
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
/// process), so an entry from before never answers again. No invalidation pass runs: the answer at
/// a later operation replaces a stale one, which until then only takes memory.
///
/// One read of each key runs at a time at each operation: a caller that finds it running awaits
/// its result instead of starting its own, also when that is an error. An error is not stored, so
/// the next caller after that runs the read again. The sender of a running read lives only in the
/// future that runs it, and all others hold receivers: when that caller is canceled, those who
/// wait learn it, and one of them runs the read.
///
/// A user never waits for a read of a visitor ([`visitors::reading`]), which has less room and may
/// be canceled at any time, but runs their own. Visitors wait for both.
pub struct ReadCache {
    stored: ByteLru<ReadKey, ReadEntry>,
    running: Mutex<HashMap<RunningKey, Answer>>,
}

/// One memoized read: which method of which project with which JSON arguments.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ReadKey {
    pub project: ProjectId,
    pub method: &'static str,
    pub args: String,
}

/// A running read, at its operation and generation, and whether it is of a visitor.
type RunningKey = (ReadKey, u64, u64, bool);

/// What a running read will answer; the channel closes without an answer if its caller leaves.
type Answer = watch::Receiver<Option<ApiResult<serde_json::Value>>>;

/// The answer of one memoized read, at the operation and generation it read.
#[derive(Clone)]
struct ReadEntry {
    op_seq: u64,
    cache_id: u64,
    value: serde_json::Value,
}

/// Takes a read off the list of running ones when its future ends, however it ends.
struct Running<'a> {
    cache: &'a ReadCache,
    key: RunningKey,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.cache.running.lock().remove(&self.key);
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
            running: Mutex::default(),
        }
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
        let visitor = visitors::reading();
        let of_user = visitor.then(|| (key.clone(), op_seq, cache_id, false));
        let key = (key, op_seq, cache_id, visitor);
        let (send, _running) = loop {
            let mut answer = {
                let mut running = self.running.lock();
                let stored = self.stored.get(&key.0);
                if let Some(entry) = stored
                    && (entry.op_seq, entry.cache_id) == (op_seq, cache_id)
                {
                    return Ok(entry.value);
                }
                let of_user = of_user.as_ref().and_then(|key| running.get(key));
                match of_user.or_else(|| running.get(&key)) {
                    Some(answer) => answer.clone(),
                    None => {
                        let (send, answer) = watch::channel(None);
                        running.insert(key.clone(), answer);
                        // Dropped in the reverse order: the read is off the list before those
                        // who wait see the channel close, so they look for another.
                        let key = key.clone();
                        break (send, Running { cache: self, key });
                    }
                }
            };
            let ended = answer.wait_for(Option::is_some).await;
            if let Ok(ended) = ended
                && let Some(value) = ended.as_ref()
            {
                return value.clone();
            }
        };
        let value = read.await;
        if let Ok(value) = &value {
            let size = size_of_value(value) + key.0.args.len() + ENTRY_BYTES;
            let newer = self.stored.get(&key.0);
            if newer.is_none_or(|entry| (entry.op_seq, entry.cache_id) < (op_seq, cache_id)) {
                let entry = ReadEntry {
                    op_seq,
                    cache_id,
                    value: value.clone(),
                };
                self.stored.insert_sized(key.0, entry, size);
            }
        }
        send.send_replace(Some(value.clone()));
        value
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use crate::server::error::ApiError;

    fn key(method: &'static str) -> ReadKey {
        ReadKey {
            project: ProjectId::new([0; 16]),
            method,
            args: String::new(),
        }
    }

    #[test]
    fn evicts_by_size() {
        let budget = 5 * (20 + ENTRY);
        let cache = ByteLru::new(budget);
        cache.insert(1, Bytes::from(vec![0; 20]));
        cache.insert(2, Bytes::from(vec![0; 20]));
        cache.insert(3, Bytes::from(vec![0; 20]));
        assert!(cache.get(&1).is_some()); // 1 is now most recently used
        cache.insert(4, Bytes::from(vec![0; 20]));
        cache.insert(5, Bytes::from(vec![0; 20]));
        cache.insert(6, Bytes::from(vec![0; 20]));
        assert!(cache.get(&1).is_some());
        assert!(cache.get(&2).is_none());
        cache.insert(7, Bytes::from(vec![0; budget / 4 + 1])); // too large, ignored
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
            tokio::time::sleep(Duration::from_millis(20)).await;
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
            tokio::time::sleep(Duration::from_millis(20)).await;
            Err(ApiError::internal("no"))
        };
        let ask = || cache.once(key("shared"), 1, 1, read());
        let (a, b, c) = tokio::join!(ask(), ask(), ask());
        assert!([a, b, c].iter().all(Result::is_err));
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(ask().await.is_err());
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    /// Longer than any read of these tests: a caller that waits this long waits forever.
    const FOREVER: Duration = Duration::from_secs(5);

    /// Those who wait for a read whose caller left get the answer of one new run.
    #[tokio::test]
    async fn a_canceled_read_leaves_nobody_waiting() {
        let cache = ReadCache::new(1 << 20);
        let runs = AtomicUsize::new(0);
        let read = async || {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(serde_json::json!("done"))
        };
        let ask = || cache.once(key("shared"), 1, 1, read());
        let canceled = tokio::time::timeout(
            Duration::from_millis(50),
            cache.once(key("shared"), 1, 1, std::future::pending()),
        );
        let waiting =
            tokio::time::timeout(FOREVER, futures::future::join_all((0..50).map(|_| ask())));
        let (canceled, answers) = tokio::join!(canceled, waiting);
        assert!(canceled.is_err());
        for answer in answers.expect("a caller waits forever") {
            assert_eq!(answer.unwrap(), serde_json::json!("done"));
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        assert!(cache.running.lock().is_empty());
    }

    /// A user runs the read that a visitor holds up, and visitors take the answer of either.
    #[tokio::test]
    async fn users_wait_for_no_visitor() {
        let cache = ReadCache::new(1 << 20);
        let permit = Some(visitors::ReadPermit::for_test());
        let ask = async |value: &str| {
            let read = async { Ok(serde_json::json!(value)) };
            cache.once(key("shared"), 1, 1, read).await
        };
        let stuck = visitors::within(
            &permit,
            cache.once(key("shared"), 1, 1, std::future::pending()),
        );
        let mut stuck = Box::pin(stuck);
        assert!(futures::poll!(&mut stuck).is_pending());
        let mut waiting = Box::pin(visitors::within(&permit, ask("visitor")));
        assert!(futures::poll!(&mut waiting).is_pending());
        let user = tokio::time::timeout(FOREVER, ask("user")).await;
        assert_eq!(user.expect("a user waits for a visitor").unwrap(), "user");
        drop(stuck);
        // The one that waits looks for a stored answer first.
        assert_eq!(waiting.await.unwrap(), "user");
        assert!(cache.running.lock().is_empty());
    }

    /// A read at a new operation doesn't wait for the one at the last, whose answer never
    /// replaces its own.
    #[tokio::test]
    async fn a_running_read_of_an_older_operation_holds_nobody_up() {
        let cache = ReadCache::new(1 << 20);
        let (go, gone) = tokio::sync::oneshot::channel();
        let old = cache.once(key("refs"), 1, 1, async {
            gone.await.unwrap();
            Ok(serde_json::json!("old"))
        });
        let new = async {
            let new = cache.once(key("refs"), 2, 1, async { Ok(serde_json::json!("new")) });
            let new = tokio::time::timeout(FOREVER, new).await;
            go.send(()).unwrap();
            new.expect("the caller waits forever")
        };
        let (old, new) = tokio::join!(old, new);
        assert_eq!(old.unwrap(), serde_json::json!("old"));
        assert_eq!(new.unwrap(), serde_json::json!("new"));
        let again = cache.once(key("refs"), 2, 1, async { Err(ApiError::internal("no")) });
        assert_eq!(again.await.unwrap(), serde_json::json!("new"));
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
