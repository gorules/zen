use ahash::HashMap;
use std::borrow::Borrow;
use std::hash::Hash;
use std::sync::RwLock;

// Keep the previous policy cache's 4096-entry budget, also for per-worker
// specializations. Rotate half at a time without duplicating variable-size keys.
pub(crate) struct Specialized<K, V, const GENERATION: usize = 2048> {
    recent: HashMap<K, V>,
    previous: HashMap<K, V>,
}

impl<K, V, const N: usize> Default for Specialized<K, V, N> {
    fn default() -> Self {
        Self {
            recent: HashMap::default(),
            previous: HashMap::default(),
        }
    }
}

impl<K: Hash + Eq, V: Clone, const N: usize> Specialized<K, V, N> {
    fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.recent
            .get(key)
            .or_else(|| self.previous.get(key))
            .cloned()
    }

    pub fn get_or_insert_with(&mut self, key: K, build: impl FnOnce() -> V) -> V {
        if let Some(found) = self.get(&key) {
            return found;
        }
        let value = build();
        if N != 0 {
            if self.recent.len() == N {
                self.previous.clear();
                std::mem::swap(&mut self.previous, &mut self.recent);
            }
            self.recent.insert(key, value.clone());
        }
        value
    }
}

pub(crate) struct Shared<K, V>(RwLock<Specialized<K, V>>);

impl<K, V> Default for Shared<K, V> {
    fn default() -> Self {
        Self(RwLock::default())
    }
}

impl<K: Hash + Eq, V: Clone> Shared<K, V> {
    pub fn get_or_build<Q>(&self, key: &Q, build: impl FnOnce() -> V) -> V
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ToOwned<Owned = K> + ?Sized,
    {
        if let Some(hit) = self.0.read().ok().and_then(|cache| cache.get(key)) {
            return hit;
        }
        // Compilation can be expensive. Recheck for a concurrent winner
        // after building outside the lock, including cached failures.
        let built = build();
        match self.0.write() {
            Ok(mut cache) => cache.get_or_insert_with(key.to_owned(), || built),
            Err(_) => built,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Shared, Specialized};

    #[test]
    fn rotates_only_the_oldest_generation_on_a_miss() {
        let mut cache = Specialized::<_, _, 2>::default();
        for key in 0..4 {
            cache.get_or_insert_with(key, || key);
        }
        assert_eq!(cache.get_or_insert_with(0, || unreachable!()), 0);
        cache.get_or_insert_with(4, || 4);
        assert_eq!(cache.get(&0), None);
        assert_eq!(cache.get(&1), None);
        for key in 2..5 {
            assert_eq!(cache.get(&key), Some(key));
        }
    }

    #[test]
    fn compilation_is_unlocked_and_keeps_the_first_cached_failure() {
        let cache = Shared::<Vec<usize>, Option<usize>>::default();
        let key = &[1, 2][..];
        let value = cache.get_or_build(key, || {
            assert_eq!(cache.get_or_build(key, || None), None);
            Some(1)
        });
        assert_eq!(value, None);
        assert_eq!(cache.get_or_build(key, || unreachable!()), None);
    }
}
