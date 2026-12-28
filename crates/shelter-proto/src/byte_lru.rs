//! A cache with a limit on its size in bytes.

use std::hash::Hash;

use bytes::Bytes;
use lru::LruCache;
use parking_lot::Mutex;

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

    /// Changes every value in place, for tests: their sizes stay as they are.
    pub fn update(&self, change: impl Fn(&mut V)) {
        for (_, (value, _)) in self.inner.lock().map.iter_mut() {
            change(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let used = || {
            let inner = cache.inner.lock();
            (inner.total, inner.map.len())
        };
        assert_eq!(used(), (budget, 5)); // exactly full
        cache.insert(6, Bytes::new());
        assert_eq!(used(), (budget - 20, 5));
        cache.insert(7, Bytes::from(vec![0; budget / 4 + 1])); // too large, ignored
        assert!(cache.get(&7).is_none());
        assert_eq!(used(), (budget - 20, 5));
        cache.insert(8, Bytes::from(vec![0; budget / 4])); // the largest that it keeps
        assert!(cache.get(&8).is_some());
    }

    #[test]
    fn a_replaced_value_gives_its_room_back() {
        let cache = ByteLru::new(4 * (20 + ENTRY));
        for _ in 0..10 {
            cache.insert(1, Bytes::from(vec![0; 20]));
        }
        cache.insert(2, Bytes::from(vec![0; 20]));
        assert!(cache.get(&1).is_some() && cache.get(&2).is_some());
    }
}
