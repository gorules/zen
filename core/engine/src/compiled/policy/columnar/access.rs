//! Logical dependencies and physical effects have different roles. Only the
//! former can demand a rule. A reference observes updates to its target, but
//! reading it must not run a later goal early. Derived collections may carry
//! references to the original members across a commit.
use super::Sheet;
use crate::compiled::policy::{Iteration, Native, PolicyPlan};
use std::sync::Arc;
use zen_types::path::DotPath;

pub(super) struct Access {
    reads: Vec<Arc<str>>,
    writes: Vec<Arc<str>>,
}

impl Access {
    fn resolve(key: &str, iteration: Option<&Iteration>) -> Option<Arc<str>> {
        let Some((name, path, owner)) = iteration else {
            return Some(Arc::from(key));
        };
        if key == name.as_ref() {
            return owner.is_none().then(|| path.clone());
        }
        let Some(relative) = DotPath::tail(key, name) else {
            return Some(Arc::from(key));
        };
        if let Some(owner) = owner {
            let (parent, _) = path.rsplit_once('.')?;
            if parent != owner.as_ref() {
                return None;
            }
            if relative == owner.as_ref() {
                return Some(Arc::from(parent));
            }
            if let Some(rest) = DotPath::tail(relative, owner) {
                return Some(Arc::from(format!("{parent}.{rest}")));
            }
        }
        Some(Arc::from(format!("{path}.{relative}")))
    }

    /// Accesses for *moving* an event. Adjacent fusion can still execute
    /// blocks which must stay in source order. In particular, never move
    /// across selection, validation, a gate, an unknown scope or a draw.
    pub(super) fn of(plan: &PolicyPlan, block: usize) -> Option<Self> {
        let flat = plan.flat(block);
        let Native::Expression { key, program, .. } = flat.native()? else {
            return None;
        };
        let p = program.program();
        if plan.gate(block).is_some() || p.needs_scope() || !p.stable() {
            return None;
        }
        let iteration = flat.iteration.as_ref();
        let mut reads = plan.blocks.dependencies[block].to_vec();
        for site in p.read_sites() {
            let path = site?;
            if path.starts_with('$') || path.contains('[') {
                return None;
            }
            // A computed path may hold a collection, one indexed item, or
            // a record copied through an alias. A consumer such as
            // chosen[0].amount does not enumerate the source, so a list
            // iteration query alone cannot prove independence. Keep the
            // commit in order unless the producer's ownership is known.
            // Adjacent fusion is still available.
            if plan.blocks.derived(path) {
                return None;
            }
            reads.push(Self::resolve(path, iteration)?);
        }
        let mut writes = vec![Self::resolve(key, iteration)?];
        for (target, path) in &plan.links {
            if writes[0].as_ref() == target.as_ref() {
                writes.push(path.clone());
            } else if let Some(rest) = DotPath::tail(&writes[0], target) {
                let linked = Arc::from(format!("{path}.{rest}"));
                writes.push(linked);
            }
        }
        Some(Self { reads, writes })
    }

    pub(super) fn commute(&self, other: &Access) -> bool {
        let clash = |xs: &[Arc<str>], ys: &[Arc<str>]| {
            xs.iter()
                .any(|x| ys.iter().any(|y| Sheet::related(x, y).is_some()))
        };
        !clash(&self.writes, &other.reads)
            && !clash(&self.writes, &other.writes)
            && !clash(&other.writes, &self.reads)
    }
}

#[cfg(test)]
mod tests {
    use super::Access;

    #[test]
    fn a_member_read_through_its_owner_depends_on_the_owner_write() {
        let iteration = ("line".into(), "order.lines".into(), Some("order".into()));
        let read = |key| Access::resolve(key, Some(&iteration)).unwrap();
        assert_eq!(read("line.quantity").as_ref(), "order.lines.quantity");
        assert_eq!(read("line.order").as_ref(), "order");
        assert_eq!(read("line.orderly").as_ref(), "order.lines.orderly");
        assert!(Access::resolve("line", Some(&iteration)).is_none());
        let reader = Access {
            reads: vec![read("line.order.discount.rate")],
            writes: vec![read("line.amount")],
        };
        let writer = Access {
            reads: Vec::new(),
            writes: vec!["order.discount".into()],
        };
        assert!(!reader.commute(&writer));
        assert!(!writer.commute(&reader));
    }
}
