//! Bounded in-memory capture store.
//!
//! The app stores a capture through the same lock the inspector reads from, so
//! reading never copies, filters or sorts captures while holding it: they are
//! shared, and that work happens outside the lock.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::capture::Capture;

#[derive(Clone, Debug)]
struct Stored {
    capture: Arc<Capture>,
    bytes: usize,
}

/// Ring of captures capped by count and encoded size.
#[derive(Debug)]
pub struct MemoryStore {
    inner: Mutex<State>,
    max_captures: usize,
    max_bytes: usize,
}

#[derive(Debug)]
struct State {
    items: VecDeque<Stored>,
    bytes: usize,
}

/// Usage numbers for `/api/meta`.
#[derive(Clone, Copy, Debug)]
pub struct StoreUsage {
    /// Captures currently stored.
    pub captures: usize,
    /// Encoded bytes currently stored.
    pub bytes: usize,
    /// Configured capture cap.
    pub max_captures: usize,
    /// Configured byte cap.
    pub max_bytes: usize,
}

impl MemoryStore {
    /// Empty store with the given caps.
    pub fn new(max_captures: usize, max_bytes: usize) -> Self {
        Self {
            inner: Mutex::new(State {
                items: VecDeque::new(),
                bytes: 0,
            }),
            max_captures,
            max_bytes,
        }
    }

    /// Inserts `capture`, evicting the oldest until both caps hold.
    pub fn insert(&self, capture: Capture) {
        let size = serde_json::to_vec(&capture)
            .map(|bytes| bytes.len())
            .unwrap_or(0);
        if size > self.max_bytes {
            return;
        }
        let capture = Arc::new(capture);
        let mut state = lock(&self.inner);
        while state.items.len() >= self.max_captures || state.bytes + size > self.max_bytes {
            let Some(old) = state.items.pop_front() else {
                break;
            };
            state.bytes = state.bytes.saturating_sub(old.bytes);
        }
        if state.bytes + size > self.max_bytes {
            return;
        }
        state.bytes += size;
        state.items.push_back(Stored {
            capture,
            bytes: size,
        });
    }

    /// Capture with this id.
    pub fn get(&self, id: &str) -> Option<Arc<Capture>> {
        lock(&self.inner)
            .items
            .iter()
            .find(|item| item.capture.id == id)
            .map(|item| Arc::clone(&item.capture))
    }

    /// The capture with the greatest id, or None when the store is empty.
    pub fn latest(&self) -> Option<Arc<Capture>> {
        lock(&self.inner)
            .items
            .iter()
            .max_by(|left, right| left.capture.id.cmp(&right.capture.id))
            .map(|item| Arc::clone(&item.capture))
    }

    /// Newest-first page of the captures that satisfy `predicate`.
    ///
    /// The cursor keeps ids smaller than itself; the predicate is applied
    /// before `limit`, and `next_cursor` is the id of the last returned item
    /// when more matching items remain. The page comes from the captures that
    /// were stored when the call started.
    pub fn page<P>(
        &self,
        cursor: Option<&str>,
        limit: usize,
        predicate: P,
    ) -> (Vec<Arc<Capture>>, Option<String>)
    where
        P: Fn(&Capture) -> bool,
    {
        let mut found = self.snapshot();
        found.retain(|capture| {
            cursor.is_none_or(|cursor| capture.id.as_str() < cursor) && predicate(capture)
        });
        found.sort_unstable_by(|left, right| right.id.cmp(&left.id));
        let limit = limit.clamp(1, 500);
        let has_more = found.len() > limit;
        found.truncate(limit);
        let next = if has_more {
            found.last().map(|capture| capture.id.clone())
        } else {
            None
        };
        (found, next)
    }

    /// The stored captures, shared and in insertion order.
    fn snapshot(&self) -> Vec<Arc<Capture>> {
        lock(&self.inner)
            .items
            .iter()
            .map(|item| Arc::clone(&item.capture))
            .collect()
    }

    /// Current usage.
    pub fn usage(&self) -> StoreUsage {
        let state = lock(&self.inner);
        StoreUsage {
            captures: state.items.len(),
            bytes: state.bytes,
            max_captures: self.max_captures,
            max_bytes: self.max_bytes,
        }
    }
}

fn lock(mutex: &Mutex<State>) -> std::sync::MutexGuard<'_, State> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    fn capture(id: &str) -> Capture {
        let mut capture: Capture =
            serde_json::from_str(include_str!("../tests/fixtures/capture_v1.json"))
                .expect("the capture fixture");
        id.clone_into(&mut capture.id);
        capture
    }

    fn store_with(ids: &[&str]) -> Arc<MemoryStore> {
        let store = Arc::new(MemoryStore::new(100, 10_000_000));
        for id in ids {
            store.insert(capture(id));
        }
        store
    }

    /// Whether another thread can use the store right now.
    fn others_can_use(store: &Arc<MemoryStore>) -> bool {
        let (done, wait) = mpsc::channel();
        let other = Arc::clone(store);
        // Not scoped: if the lock is held, this thread outlives the check.
        std::thread::spawn(move || {
            other.insert(capture("z"));
            let _ = done.send(());
        });
        wait.recv_timeout(Duration::from_secs(2)).is_ok()
    }

    #[test]
    fn the_app_can_store_while_a_page_is_filtered() {
        let store = store_with(&["a", "b"]);
        let free = std::cell::Cell::new(true);
        let probe = Arc::clone(&store);
        let (items, _) = store.page(None, 10, |item| {
            if item.id == "a" {
                free.set(others_can_use(&probe));
            }
            true
        });
        assert!(free.get(), "the lock was held while filtering");
        assert_eq!(items.len(), 2, "a page is a snapshot");
    }

    #[test]
    fn reading_does_not_copy_the_stored_captures() {
        let store = store_with(&["a"]);
        let (first, _) = store.page(None, 10, |_| true);
        let (second, _) = store.page(None, 10, |_| true);
        let one = store.get("a").expect("stored");
        let newest = store.latest().expect("stored");
        let stored = first[0].path.as_ptr();
        for (name, other) in [
            ("page", second[0].path.as_ptr()),
            ("get", one.path.as_ptr()),
            ("latest", newest.path.as_ptr()),
        ] {
            assert!(std::ptr::eq(stored, other), "{name} copied the capture");
        }
    }

    fn ids<T: std::borrow::Borrow<Capture>>(items: &[T]) -> Vec<String> {
        items.iter().map(|item| item.borrow().id.clone()).collect()
    }

    #[test]
    fn pages_are_newest_first_whatever_the_insertion_order() {
        let store = store_with(&["b", "e", "a", "d", "c"]);
        let (items, next) = store.page(None, 2, |item| item.id != "d");
        assert_eq!(ids(&items), ["e", "c"]);
        assert_eq!(next.as_deref(), Some("c"));
        let (items, next) = store.page(next.as_deref(), 2, |item| item.id != "d");
        assert_eq!(ids(&items), ["b", "a"]);
        assert_eq!(next, None);
    }
}
