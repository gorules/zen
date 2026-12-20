//! Bound the number of layouts separately from the number of instructions.
//! A long-lived shape can serve any number of live prepared programs. A
//! worker keeps neither those programs nor values from a previous request.
use super::{count, unique, Arc, HashMap, Key, Plans, Rc};
use ahash::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Weak;

// One ticket per site that actually binds, even if a prepared program moves
// between workers. This counter only schedules collection. The weak
// reference determines whether an instruction has actually expired.
static EXPIRED: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub(super) struct Identity {
    pub(super) id: usize,
}

impl Identity {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self { id: unique() })
    }
}

impl Drop for Identity {
    fn drop(&mut self) {
        EXPIRED.fetch_add(1, Ordering::Relaxed);
    }
}

struct Expirations(usize);

impl Default for Expirations {
    fn default() -> Self {
        Self(EXPIRED.load(Ordering::Relaxed))
    }
}

impl Expirations {
    // Only check on insertion. Enough sites must have expired to cover
    // the cost of a sweep. Small maps can retain a bounded stale tail.
    fn due(&self, len: usize) -> bool {
        len >= 64 && EXPIRED.load(Ordering::Relaxed).wrapping_sub(self.0) >= len / 2
    }
}

pub(super) struct Sites<V> {
    entries: HashMap<usize, (Weak<Identity>, V)>,
    expired: Expirations,
}

impl<V> Default for Sites<V> {
    fn default() -> Self {
        Self {
            entries: HashMap::default(),
            expired: Expirations::default(),
        }
    }
}

impl<V: Clone> Sites<V> {
    pub(super) fn get(&self, site: &Identity) -> Option<V> {
        self.entries.get(&site.id).map(|(_, plan)| plan.clone())
    }

    pub(super) fn insert(&mut self, site: &Arc<Identity>, value: V) -> usize {
        let len = self.entries.len();
        if self.expired.due(len) {
            self.expired = Expirations::default();
            self.entries.retain(|_, (site, _)| site.strong_count() != 0);
            if self.entries.len() < self.entries.capacity() / 4 {
                self.entries.shrink_to_fit();
            }
        }
        let retired = len - self.entries.len();
        self.entries.insert(site.id, (Arc::downgrade(site), value));
        retired
    }
}

// A flat table for each base shape avoids a recursive ownership chain.
// Under pressure, keep a few alternative append sequences per live site,
// including all their predecessors. A thousand independent writes to the
// same record need only one retained sequence.
#[derive(Default)]
pub(super) struct Transitions {
    edges: HashMap<(usize, Key), Rc<Plans>>,
    sweep_at: usize,
    expired: Expirations,
}

impl Transitions {
    pub(super) fn append(&mut self, parent: usize, name: &Key) -> Rc<Plans> {
        let key = (parent, name.clone());
        if let Some(plans) = self.edges.get(&key) {
            count("layout transition hit", 1);
            return plans.clone();
        }
        count("layout transition miss", 1);
        let len = self.edges.len();
        if len >= self.sweep_at.max(64) || self.expired.due(len) {
            self.sweep(parent);
        }
        let plans = Plans::new();
        self.edges.insert(key, plans.clone());
        plans
    }

    fn sweep(&mut self, parent: usize) {
        self.expired = Expirations::default();
        // IDs increase along every path. Visit children before parents
        // and charge only the ends of retained paths to a site's budget.
        let mut order: Vec<_> = self
            .edges
            .iter()
            .map(|((prefix, _), plans)| (*prefix, plans))
            .collect();
        order.sort_unstable_by_key(|(_, plans)| std::cmp::Reverse(plans.id));
        let mut variants = HashMap::<usize, usize>::default();
        let mut admit = |id| {
            let used = variants.entry(id).or_default();
            if *used >= 4 {
                return false;
            }
            *used += 1;
            true
        };
        let mut keep = HashSet::default();
        // A binding can be requested only after a whole span of appends.
        // Its in-progress prefix does not yet have a site to keep it live.
        keep.insert(parent);
        for (prefix, plans) in order {
            let mut live = keep.contains(&plans.id) || Rc::strong_count(plans) > 1;
            if !live {
                // Charge all the sites sharing an endpoint together. A
                // wide program must not multiply its layout allowance
                // just because every site observes the same variants.
                for (&id, (site, _)) in &plans.sites.borrow().entries {
                    live |= site.strong_count() != 0 && admit(id);
                }
                if plans.record.get().is_some() || plans.plain.get().is_some() {
                    live |= admit(0);
                }
            }
            if live {
                keep.insert(plans.id);
                keep.insert(prefix);
            }
        }
        let before = self.edges.len();
        self.edges.retain(|_, plans| keep.contains(&plans.id));
        let retained = self.edges.len();
        if retained < self.edges.capacity() / 4 {
            self.edges.shrink_to_fit();
        }
        if before != retained {
            count("layout transitions retired", before - retained);
        }
        self.sweep_at = retained.saturating_mul(2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::leaf::Leaf;
    use crate::compiled::runtime::layout::{self, Descriptor, Fields, Site};

    #[test]
    fn descriptors_reuse_live_sites_and_release_replaced_programs() {
        let first = Descriptor::default();
        let second = Descriptor::default();
        let original = Site::<usize>::default();
        let kept = first.item_hints(&original, || 7);
        let sites = vec![original.clone(); 2048];
        for (index, site) in sites.iter().enumerate() {
            assert_eq!(*first.item_hints(site, || index), index);
            assert_eq!(*second.item_hints(site, || !index), !index);
        }
        for (index, site) in sites.iter().enumerate() {
            assert_eq!(*second.item_hints(site, || unreachable!()), !index);
            assert_eq!(*first.item_hints(site, || unreachable!()), index);
        }
        let plans = first.hints.plans.get().unwrap();
        let high = plans.sites.borrow().entries.capacity();
        let held = first.item_hints(&sites[1023], || unreachable!());
        drop(sites);
        let replacement = original.clone();
        assert_eq!(*first.item_hints(&replacement, || 9), 9);
        assert_eq!(plans.sites.borrow().entries.len(), 2);
        assert!(plans.sites.borrow().entries.capacity() < high / 2);
        assert_eq!(*held, 1023);
        assert_eq!(*kept, 7);
        assert_eq!(*first.item_hints(&original, || unreachable!()), 7);
    }

    #[test]
    fn changed_edges_do_not_reuse_receiver_or_root_proofs() {
        let base: Fields<'_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|key| (Key::from(key), Leaf::nulls(1)))
            .collect::<Vec<_>>()
            .into();
        let prefix = base.prefix();
        let site = Site::default();
        for i in 0..200 {
            let mut fields = base.clone();
            fields.push((Key::from(format!("k{i}")), Leaf::nulls(1)));
            assert!(fields.record_layout() && fields.plain_trace_fields());
            assert_eq!(*site.bind(&fields, || fields.receiver("x.y")), None);
        }
        for warm in [false, true] {
            layout::record();
            for (key, record, plain, receiver) in [
                ("x", true, true, Some(5)),
                ("a.y", false, false, None),
                ("x.z", true, false, None),
                ("", false, false, Some(5)),
            ] {
                let mut fields = base.clone();
                fields.push((key.into(), Leaf::nulls(1)));
                fields.push(("tail".into(), Leaf::nulls(1)));
                assert!(prefix.matches(&fields, 5));
                assert_eq!(fields.record_layout(), record);
                assert_eq!(fields.plain_trace_fields(), plain);
                assert_eq!(*site.bind(&fields, || fields.receiver("x.y")), receiver);
            }
            let log = layout::counts();
            if warm {
                assert!(!log.iter().any(|&(name, _)| matches!(
                    name,
                    "layout binding miss" | "root layout fields" | "trace root layout fields"
                )));
            }
        }
    }

    #[test]
    fn warm_append_paths_survive_interleaving_and_deferred_binding() {
        let base: Fields<'_> = (0..5)
            .map(|i| (Key::from(format!("base{i}")), Leaf::nulls(1)))
            .collect::<Vec<_>>()
            .into();
        let shape = base.shape().unwrap();
        let sites = vec![Site::<usize>::default(); 1100];
        let mut variants = vec![];
        for branch in 0..3 {
            let names: Vec<_> = (0..sites.len())
                .map(|i| Key::from(format!("out{branch}_{i}")))
                .collect();
            variants.push(names);
        }
        for warm in [false, true] {
            layout::record();
            for (branch, names) in variants.iter().enumerate() {
                let mut fields = base.clone();
                for (i, (key, site)) in names.iter().zip(&sites).enumerate() {
                    fields.push((key.clone(), Leaf::nulls(1)));
                    if branch < 2 || i + 1 == sites.len() {
                        let value = site.bind(&fields, || {
                            assert!(!warm);
                            branch * sites.len() + i
                        });
                        assert_eq!(*value, branch * sites.len() + i);
                    }
                }
            }
            let log = layout::counts();
            if warm {
                assert_eq!(
                    log.iter()
                        .filter(|&&(op, _)| op == "layout transition hit")
                        .count(),
                    sites.len() * variants.len()
                );
                assert!(!log.iter().any(|&(op, _)| op == "layout transition miss"));
            }
        }
        let table = shape.extensions.get().unwrap();
        let high = table.borrow().edges.capacity();
        drop(sites);
        let next = Site::<usize>::default();
        for i in 0..4096 {
            let mut fields = base.clone();
            fields.push((Key::from(format!("new{i}")), Leaf::nulls(1)));
            assert_eq!(*next.bind(&fields, || i), i);
        }
        assert!(table.borrow().edges.len() <= 64);
        assert!(table.borrow().edges.capacity() < high / 2);
    }
}
