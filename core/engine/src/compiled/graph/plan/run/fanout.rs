use super::store::Flat;
use super::trace::Routes;
use super::Run;
use crate::compiled::graph::plan::SegPlan;
use crate::compiled::graph::{Body, Kind};
use crate::compiled::leaf::Bits;
use crate::compiled::vm::Edges;
use std::rc::Rc;

impl<'a> Run<'_, 'a> {
    // Assembly normally visits groups in first-hit DFS order. Recover the
    // first path that writes each field without rebuilding those groups.
    pub(super) fn order_columns(&mut self, seg: &SegPlan, leaves: &mut Vec<Flat<'a>>) {
        let mut paths = vec![0u64; self.store.rows];
        for (i, d) in seg.order.iter().enumerate() {
            let right = self.store.mask(seg, d.active[1]);
            let bit = 1u64 << (seg.order.len() - i - 1);
            for row in Bits::rows(&right) {
                paths[row] |= bit;
            }
        }
        if self.store.errors.generation() != 0 {
            paths = paths
                .into_iter()
                .enumerate()
                .filter_map(|(row, path)| self.store.errors.ok(row).then_some(path))
                .collect();
        }
        let mut first = ahash::HashMap::default();
        for (i, d) in seg.order.iter().enumerate() {
            let bit = 1u64 << (seg.order.len() - i - 1);
            let mut earliest = [None; 2];
            for &path in &paths {
                let at = &mut earliest[usize::from(path & bit != 0)];
                *at = Some(path.min(at.unwrap_or(path)));
            }
            first.extend(d.arms.into_iter().zip(earliest));
        }
        let common = paths.into_iter().min().unwrap_or_default();
        let mut order = ahash::HashMap::default();
        for (index, (key, _)) in self.layout.columns.iter().enumerate() {
            order.insert(key.clone(), (common, index));
        }
        let mut next = order.len();
        for &(node, _) in &seg.views {
            let Some(step) = self.graph.step_at(node) else {
                continue;
            };
            let Kind::Node {
                body: Body::Expression { keys, .. },
                transform,
            } = &step.kind
            else {
                continue;
            };
            if !transform.pass_through {
                order.clear();
            }
            let Some(path) = first.get(&node).copied().unwrap_or(Some(common)) else {
                continue;
            };
            for key in keys.iter() {
                let rank = (path, next);
                let entry = order.entry(key.clone()).or_insert(rank);
                *entry = (*entry).min(rank);
                next += 1;
            }
        }
        if self.store.errors.generation() != 0 {
            leaves.retain(|(key, _, _)| order.contains_key(key));
        }
        leaves.sort_by_key(|(key, _, _)| order.get(key).copied());
    }

    fn joined_branch(
        &mut self,
        seg: &SegPlan,
        positions: Option<&Rc<[usize]>>,
        truths: &[Option<Rc<[u64]>>],
        reach: &[u64],
    ) -> Option<(std::sync::Arc<SegPlan>, Option<Rc<[usize]>>)> {
        let [Some(take), Some(rest)] = truths else {
            return None;
        };
        // Keep uniform outcomes on the ordinary single-child path. A real
        // split must also cover every live row, with no third (miss) group.
        if Rc::ptr_eq(take, &self.store.ones)
            || !reach.iter().zip(take.iter()).any(|(&r, &a)| r & a != 0)
            || !reach.iter().zip(take.iter()).any(|(&r, &a)| r & !a != 0)
        {
            return None;
        }
        if !Rc::ptr_eq(rest, &self.store.ones)
            && reach
                .iter()
                .zip(take.iter().zip(rest.iter()))
                .any(|(&rows, (&a, &b))| rows & !(a | b) != 0)
        {
            return None;
        }
        let (child, split) = seg.joined(self.graph, self.layout)?;
        // An entirely absent input column can acquire its first visible
        // position on just one arm. Leave that ordering to group assembly.
        if seg.order.is_empty()
            && !child.order.is_empty()
            && (0..self.layout.columns.len()).any(|i| self.store.absent(seg, i as super::SlotId))
        {
            return None;
        }
        self.store.produce(split, take.clone());
        crate::compiled::census::Census::movement(
            "reconverged switch",
            positions.map_or(self.store.rows, |p| p.len()),
            0,
        );
        Some((child, positions.cloned()))
    }

    pub(super) fn fan_out(
        &mut self,
        seg: &SegPlan,
        positions: Option<&Rc<[usize]>>,
        first: bool,
        truths: &[Option<Rc<[u64]>>],
        ids: &[std::sync::Arc<str>],
        children: &mut Edges<Self>,
    ) {
        let start = self.trace.is_some().then(std::time::Instant::now);
        let rows = self.store.rows;
        let words = truths.len().div_ceil(64).max(1);
        let ones = self.store.ones.clone();
        // The original selection is the complete continuation when every
        // predicate is uniform. No partition or row gather is required.
        if truths
            .iter()
            .all(|t| t.as_ref().is_none_or(|t| Rc::ptr_eq(t, &ones)))
        {
            let mut key = smallvec::SmallVec::<[u64; 1]>::from_elem(0, words);
            for (index, truth) in truths.iter().enumerate() {
                if truth.is_some() {
                    key[index / 64] |= 1 << (index % 64);
                    if first {
                        break;
                    }
                }
            }
            if let Some(start) = start {
                let groups = [(key.to_vec(), None)];
                self.trace_switch(
                    seg,
                    positions,
                    ids,
                    Routes::Groups(&groups),
                    start.elapsed().as_nanos() as u64,
                );
            }
            self.follow(seg, &key, positions.cloned(), children);
            return;
        }
        let owned: Vec<u64>;
        let reach_bits: &[u64] = match positions {
            None => &ones,
            Some(p) => {
                let mut bits = vec![0u64; rows.div_ceil(64)];
                p.iter().for_each(|&row| Bits::set(&mut bits, row, true));
                owned = bits;
                &owned
            }
        };
        if first && !self.nested {
            if let Some(branch) = self.joined_branch(seg, positions, truths, reach_bits) {
                if let Some(start) = start {
                    if let [Some(take), _] = truths {
                        self.trace_switch(
                            seg,
                            positions,
                            ids,
                            Routes::Exclusive(take),
                            start.elapsed().as_nanos() as u64,
                        );
                    }
                }
                children.push(branch);
                return;
            }
        }
        let mut keys: Vec<u64> = Vec::with_capacity(words * (truths.len() + 1));
        let mut sets: Vec<Vec<usize>> = Vec::with_capacity(truths.len() + 1);
        let members = |bits: &[u64]| -> Vec<usize> {
            let mut found =
                Vec::with_capacity(bits.iter().map(|word| word.count_ones() as usize).sum());
            found.extend(Bits::rows(bits));
            found
        };
        if first {
            let mut remaining = reach_bits.to_vec();
            let mut hits = vec![0u64; remaining.len()];
            for (index, truth) in truths.iter().enumerate() {
                let Some(truth) = truth else {
                    continue;
                };
                let hit = &mut hits[..remaining.len().min(truth.len())];
                hit.iter_mut()
                    .zip(remaining.iter().zip(truth.iter()))
                    .for_each(|(h, (r, t))| *h = r & t);
                if Bits::none(hit) {
                    continue;
                }
                let at = keys.len();
                keys.resize(at + words, 0);
                keys[at + index / 64] |= 1 << (index % 64);
                remaining
                    .iter_mut()
                    .zip(hit.iter())
                    .for_each(|(r, h)| *r &= !h);
                sets.push(match *hit == *reach_bits {
                    true => Vec::new(),
                    false => members(hit),
                });
            }
            if !Bits::none(&remaining) {
                keys.resize(keys.len() + words, 0);
                sets.push(match remaining.as_slice() == reach_bits {
                    true => Vec::new(),
                    false => members(&remaining),
                });
            }
        } else if words == 1 {
            let mut last = 0usize;
            let mut visit = |row: usize| {
                let key = truths
                    .iter()
                    .enumerate()
                    .filter(|(_, t)| t.as_ref().is_some_and(|t| Bits::get(t, row)))
                    .fold(0u64, |k, (index, _)| k | 1 << index);
                let at = match keys.get(last).is_some_and(|k| *k == key) {
                    true => last,
                    false => match keys.iter().position(|k| *k == key) {
                        Some(g) => g,
                        None => {
                            keys.push(key);
                            sets.push(Vec::new());
                            keys.len() - 1
                        }
                    },
                };
                sets[at].push(row);
                last = at;
            };
            match positions {
                Some(p) => p.iter().for_each(|&row| visit(row)),
                None => (0..rows).for_each(&mut visit),
            }
        } else {
            let mut key = vec![0u64; words];
            let mut last: Option<usize> = None;
            let mut visit = |row: usize| {
                key.fill(0);
                for (index, truth) in truths.iter().enumerate() {
                    if truth.as_ref().is_some_and(|t| Bits::get(t, row)) {
                        key[index / 64] |= 1 << (index % 64);
                    }
                }
                let at = match last
                    .filter(|&g| keys.get(g * words..(g + 1) * words) == Some(key.as_slice()))
                {
                    Some(g) => g,
                    None => match keys.chunks_exact(words).position(|k| k == key.as_slice()) {
                        Some(g) => g,
                        None => {
                            keys.extend_from_slice(&key);
                            sets.push(Vec::new());
                            sets.len() - 1
                        }
                    },
                };
                sets[at].push(row);
                last = Some(at);
            };
            match positions {
                Some(p) => p.iter().for_each(|&row| visit(row)),
                None => (0..rows).for_each(&mut visit),
            }
        }
        if let Some(start) = start {
            let groups: Box<super::trace::Groups> = keys
                .chunks_exact(words)
                .zip(&sets)
                .map(|(key, members)| {
                    (
                        key.to_vec(),
                        (!members.is_empty()).then(|| Rc::from(members.as_slice())),
                    )
                })
                .collect();
            let ns = start.elapsed().as_nanos() as u64;
            self.trace_switch(seg, positions, ids, Routes::Groups(&groups), ns);
        }
        for (key, members) in keys.chunks_exact(words).zip(sets) {
            let members: Option<Rc<[usize]>> = match (members.is_empty(), members.len() == rows) {
                (true, _) => positions.cloned(),
                (false, true) => None,
                (false, false) => Some(members.into()),
            };
            self.follow(seg, key, members, children);
        }
    }

    fn follow(
        &mut self,
        seg: &SegPlan,
        key: &[u64],
        rows: Option<Rc<[usize]>>,
        children: &mut Edges<Self>,
    ) {
        let child = seg.child(self.graph, self.layout, key);
        match child.as_ref() {
            Ok(child) => children.push((child.clone(), rows)),
            Err(refusal) => {
                let error = Rc::new(
                    crate::compiled::host::NodeError::new(
                        std::sync::Arc::from(""),
                        refusal.to_string(),
                    )
                    .failure(),
                );
                let count = rows.as_ref().map_or(self.store.rows, |at| at.len());
                for i in 0..count {
                    self.store
                        .errors
                        .share(rows.as_ref().map_or(i, |at| at[i]), &error);
                }
            }
        }
    }
}
