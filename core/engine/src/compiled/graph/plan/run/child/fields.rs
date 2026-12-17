//! A switch can finish with a different set of fields per branch. Project
//! those fields only when one column order preserves every branch's order.
use super::Store;
use crate::compiled::leaf::{Bits, Field, Leaf};
use std::rc::Rc;
use zen_types::path::DotPath;
use zen_types::symbol::Symbol;

impl<'a> Store<'a> {
    pub(super) fn branch_fields(&self) -> Option<Vec<Field<'a>>> {
        if self.errors.generation() != 0 || self.groups.is_empty() {
            return None;
        }
        let mut paths = Vec::new();
        let mut locations = vec![(usize::MAX, 0); self.rows];
        for (group_id, group) in self.groups.iter().enumerate() {
            if group.materialized {
                return None;
            }
            let mut next = 0;
            for (name, _, _) in &group.leaves {
                if name.is_empty() || !DotPath::plain(name) {
                    return None;
                }
                match paths.iter().position(|p| p == name) {
                    Some(i) if i >= next => next = i + 1,
                    Some(_) => return None,
                    None => {
                        paths.push(name.clone());
                        next = paths.len();
                    }
                }
            }
            match &group.positions {
                Some(rows) => {
                    for (local, &row) in rows.iter().enumerate() {
                        locations[row] = (group_id, local);
                    }
                }
                None => {
                    for (row, place) in locations.iter_mut().enumerate() {
                        *place = (group_id, row);
                    }
                }
            }
        }
        if locations.iter().any(|(g, _)| *g == usize::MAX) {
            return None;
        }
        let locations: Rc<[_]> = locations.into();
        let mut fields = Vec::with_capacity(paths.len());
        for path in paths {
            let mut sources = Vec::with_capacity(self.groups.len());
            let mut present = vec![0; self.rows.div_ceil(64)];
            for group in &self.groups {
                let Some((_, leaf, mask)) = group.leaves.iter().find(|(name, _, _)| *name == path)
                else {
                    sources.push(Leaf::nulls(
                        group.positions.as_ref().map_or(self.rows, |r| r.len()),
                    ));
                    continue;
                };
                let values = match (&group.positions, leaf.scatter_parts()) {
                    (Some(rows), Some((inner, local))) if Rc::ptr_eq(rows, local) => inner.clone(),
                    (Some(rows), _) => leaf.pick(rows),
                    (None, _) => leaf.clone(),
                };
                let mut bits = values.valued(values.len());
                if let Some(rows) = &group.positions {
                    for (i, &row) in rows.iter().enumerate() {
                        if Bits::get(&bits, i) && mask.as_ref().is_none_or(|m| Bits::get(m, row)) {
                            Bits::set(&mut present, row, true);
                        }
                    }
                } else {
                    if let Some(mask) = mask {
                        Bits::and(&mut bits, mask);
                    }
                    present = bits;
                }
                sources.push(values);
            }
            let leaf = if sources.len() == 1 && self.groups[0].positions.is_none() {
                sources.pop()?
            } else {
                Leaf::stitched(sources, locations.clone())
            };
            fields.push((Symbol::from(path.as_ref()), leaf, present.into()));
        }
        Some(fields)
    }
}
