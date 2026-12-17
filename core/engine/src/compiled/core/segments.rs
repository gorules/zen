use ahash::HashMap;
use std::borrow::Borrow;
use std::hash::Hash;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// One admission budget for the entire replay tree or bound layout. Entries
/// live as long as their root. A miss beyond the limit still executes normally.
#[derive(Clone)]
pub(crate) struct BranchBudget(Arc<AtomicUsize>);

impl Default for BranchBudget {
    fn default() -> Self {
        Self(Arc::new(AtomicUsize::new(4096)))
    }
}

impl BranchBudget {
    fn admit(&self) -> bool {
        self.0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
    }
}

struct Entries<K, S> {
    by_key: HashMap<K, (usize, S)>,
    incomplete: bool,
}

pub(crate) struct Children<K, S> {
    budget: BranchBudget,
    cache: RwLock<Entries<K, S>>,
}

impl<K: Hash + Eq, S: Clone> Children<K, S> {
    pub(crate) fn new(budget: BranchBudget) -> Self {
        Self {
            budget,
            cache: RwLock::new(Entries {
                by_key: HashMap::default(),
                incomplete: false,
            }),
        }
    }

    pub(crate) fn get<Q>(&self, key: &Q, build: impl FnOnce(BranchBudget) -> S) -> S
    where
        K: Borrow<Q>,
        Q: Hash + Eq + ToOwned<Owned = K> + ?Sized,
    {
        let found = |cache: &Entries<K, S>| cache.by_key.get(key).map(|(_, child)| child.clone());
        if let Some(child) = self.cache.read().ok().and_then(|cache| found(&cache)) {
            return child;
        }
        let built = build(self.budget.clone());
        let Ok(mut cache) = self.cache.write() else {
            return built;
        };
        if let Some(child) = found(&cache) {
            return child;
        }
        if self.budget.admit() {
            let position = cache.by_key.len();
            cache
                .by_key
                .insert(key.to_owned(), (position, built.clone()));
        } else {
            cache.incomplete = true;
        }
        built
    }

    /// Diagnostics visit children in admission order, outside the lock. The
    /// caller must distinguish a partial snapshot from an empty subtree.
    pub(crate) fn each<E>(&self, mut visit: impl FnMut(&S) -> Result<(), E>) -> Result<bool, E> {
        let (mut snapshot, complete) = match self.cache.read() {
            Ok(cache) => (
                cache.by_key.values().cloned().collect::<Vec<_>>(),
                !cache.incomplete,
            ),
            Err(_) => return Ok(false),
        };
        snapshot.sort_unstable_by_key(|(position, _)| *position);
        for (_, child) in snapshot {
            visit(&child)?;
        }
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use super::{BranchBudget, Children};
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    #[test]
    fn visits_a_snapshot_in_admission_order_without_holding_a_lock() {
        let children: Children<Vec<u64>, u32> = Children::new(Default::default());
        assert_eq!(children.get(&[2][..], |_| 20), 20);
        assert_eq!(children.get(&[1][..], |_| 10), 10);
        assert_eq!(children.get(&[2][..], |_| unreachable!()), 20);
        let mut seen = Vec::new();
        let visited: Result<_, ()> = children.each(|child| {
            children.get(&[3][..], |_| 30);
            seen.push(*child);
            Ok(())
        });
        assert_eq!(visited, Ok(true));
        assert_eq!(seen, vec![20, 10]);
        assert_eq!(
            children.each(|child| if *child == 20 { Err(*child) } else { Ok(()) }),
            Err(20)
        );
    }

    #[test]
    fn descendants_share_slots_and_uncached_paths_still_execute() {
        let budget = BranchBudget(Arc::new(AtomicUsize::new(2)));
        let root: Children<u32, Arc<Children<u32, u32>>> = Children::new(budget);
        let child = root.get(&1, |budget| Arc::new(Children::new(budget)));
        child.get(&2, |_| 2);
        assert_eq!(child.get(&3, |_| 3), 3);
        assert_eq!(child.get(&3, |_| 4), 4);
        assert_eq!(child.get(&2, |_| unreachable!()), 2);
        assert_eq!(child.each(|_| Ok::<_, ()>(())), Ok(false));
        assert_eq!(root.each(|_| Ok::<_, ()>(())), Ok(true));
    }
}
