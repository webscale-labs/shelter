//! A byte-budgeted LRU cache.

use std::hash::Hash;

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

#[cfg(test)]
mod tests {
    use super::*;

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
}
