use ahash::HashMap;
use std::borrow::Borrow;
use std::hash::Hash;

// Keep the previous policy cache's 4096-entry budget, also for per-worker
// specializations. Rotate half at a time without duplicating variable-size keys.
#[derive(Debug)]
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
    pub(crate) fn get<Q: Hash + Eq + ?Sized>(&self, key: &Q) -> Option<V>
    where
        K: Borrow<Q>,
    {
        self.recent
            .get(key)
            .or_else(|| self.previous.get(key))
            .cloned()
    }

    // The caller can retain a reusable signature buffer. Persist a copy
    // only when there is a new specialization to keep.
    pub fn get_or_insert_with(&mut self, key: &K, build: impl FnOnce() -> V) -> V
    where
        K: Clone,
    {
        if let Some(found) = self.get(key) {
            return found;
        }
        let value = build();
        if N != 0 {
            self.insert_new(key.clone(), value.clone());
        }
        value
    }

    // Split lookup from publication when constructing a value can enter
    // another cache on this thread. Report the number of retired entries.
    pub(crate) fn insert_new(&mut self, key: K, value: V) -> usize {
        if N == 0 {
            return 0;
        }
        let mut retired = 0;
        if self.recent.len() == N {
            retired = self.previous.len();
            self.previous.clear();
            std::mem::swap(&mut self.previous, &mut self.recent);
        }
        self.recent.insert(key, value);
        retired
    }
}

#[cfg(test)]
mod tests {
    use super::Specialized;

    #[test]
    fn rotates_only_the_oldest_generation_on_a_miss() {
        let mut cache = Specialized::<_, _, 2>::default();
        for key in 0..4 {
            cache.get_or_insert_with(&key, || key);
        }
        assert_eq!(cache.get_or_insert_with(&0, || unreachable!()), 0);
        cache.get_or_insert_with(&4, || 4);
        assert_eq!(cache.get(&0), None);
        assert_eq!(cache.get(&1), None);
        for key in 2..5 {
            assert_eq!(cache.get(&key), Some(key));
        }
    }
}
