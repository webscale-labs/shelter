//! What the limits of the server share: a wait that ends, a semaphore for each user, project, or job,
//! and an account of memory ([`MemoryBudget`]).

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

/// Takes `count` permits of `limit`; `None` if they are not free within `wait`.
pub async fn take(
    limit: Arc<Semaphore>,
    count: u32,
    wait: Duration,
) -> Option<OwnedSemaphorePermit> {
    let permit = timeout(wait, limit.acquire_many_owned(count));
    permit.await.ok()?.ok()
}

/// A semaphore for each key, as long as someone holds or waits for a permit of it.
pub struct Keyed<K> {
    permits: usize,
    used: Mutex<HashMap<K, Weak<Semaphore>>>,
}

impl<K: Eq + Hash> Keyed<K> {
    /// Each key has `permits`, but at least one.
    pub fn new(permits: usize) -> Self {
        Self {
            permits: permits.max(1),
            used: Mutex::default(),
        }
    }

    /// The permits of each key.
    pub fn permits(&self) -> usize {
        self.permits
    }

    pub fn of(&self, key: K) -> Arc<Semaphore> {
        let mut used = self.used.lock();
        if let Some(limit) = used.get(&key).and_then(Weak::upgrade) {
            return limit;
        }
        used.retain(|_, limit| limit.strong_count() > 0);
        let limit = Arc::new(Semaphore::new(self.permits));
        used.insert(key, Arc::downgrade(&limit));
        limit
    }
}

/// Bytes of memory that several may take together.
pub struct MemoryBudget {
    most: u64,
    used: AtomicU64,
}

impl MemoryBudget {
    pub fn new(most: u64) -> Self {
        Self {
            most,
            used: AtomicU64::new(0),
        }
    }

    pub fn most(&self) -> u64 {
        self.most
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }
}

/// What one of them takes of a [`MemoryBudget`], until it is dropped.
pub struct MemoryShare {
    budget: Arc<MemoryBudget>,
    bytes: AtomicU64,
}

impl MemoryShare {
    pub fn new(budget: &Arc<MemoryBudget>) -> Self {
        Self {
            budget: budget.clone(),
            bytes: AtomicU64::new(0),
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Takes `bytes` more, if there is room.
    pub fn try_add(&self, bytes: u64) -> bool {
        let more = |used: u64| {
            used.checked_add(bytes)
                .filter(|sum| *sum <= self.budget.most)
        };
        let added = (self.budget.used)
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, more)
            .is_ok();
        if added {
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        added
    }

    pub fn budget(&self) -> &MemoryBudget {
        &self.budget
    }

    /// Gives back `bytes` of what it has.
    pub fn release(&self, bytes: u64) {
        self.bytes.fetch_sub(bytes, Ordering::Relaxed);
        self.budget.used.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// Takes `bytes` in all, even if there is no room.
    pub fn set(&self, bytes: u64) {
        self.budget.used.fetch_add(bytes, Ordering::Relaxed);
        let old = self.bytes.swap(bytes, Ordering::Relaxed);
        self.budget.used.fetch_sub(old, Ordering::Relaxed);
    }
}

impl Drop for MemoryShare {
    fn drop(&mut self) {
        self.set(0);
    }
}
