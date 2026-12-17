use crate::compiled::leaf::{Bits, Leaf};
use std::rc::Rc;
use zen_expression::lane::{Column, Values};

pub(super) type Hint = Option<(Rc<[i32]>, usize)>;

enum Part<'p> {
    Codes(&'p [i32], usize, Option<(&'p [u64], usize)>),
    Bits(&'p [u64], usize, Option<(&'p [u64], usize)>),
}

pub(super) struct Dedup;

impl Dedup {
    pub(super) fn distinct(
        leaves: &[Leaf],
        hints: &[Hint],
        positions: Option<&Rc<[usize]>>,
        rows: usize,
    ) -> Option<(Vec<usize>, Vec<u32>)> {
        let local = positions.map_or(rows, |p| p.len());
        if leaves.is_empty() || local < 16 {
            return None;
        }
        // Most numeric lanes cannot share results. Reject them before
        // allocating validity buffers or building a dictionary key.
        for (at, leaf) in leaves.iter().enumerate() {
            if hints.get(at).is_none_or(Option::is_none)
                && (leaf.records().is_some()
                    || !matches!(
                        leaf.column().values,
                        Values::Dict { .. } | Values::Bool { .. }
                    ))
            {
                return None;
            }
        }
        let held: Vec<Option<Vec<u64>>> = leaves
            .iter()
            .map(|leaf| leaf.records().is_some().then(|| leaf.validity(rows)))
            .collect();
        let mut parts: Vec<Part> = Vec::with_capacity(leaves.len());
        for (at, (leaf, held)) in leaves.iter().zip(&held).enumerate() {
            let column = match held {
                Some(bits) => Column {
                    values: Values::Any(&[]),
                    validity: Some((bits.as_slice(), 0)),
                },
                None => leaf.column(),
            };
            let hint = hints.get(at).and_then(Option::as_ref);
            parts.push(match (hint, column.values) {
                (Some((codes, size)), _) => Part::Codes(codes, *size, column.validity),
                (None, Values::Dict { keys, values }) => {
                    Part::Codes(keys, values.len(), column.validity)
                }
                (None, Values::Bool { bits, offset }) => Part::Bits(bits, offset, column.validity),
                _ => return None,
            });
        }
        Self::groups(&parts, positions, rows)
    }

    fn groups(
        parts: &[Part],
        positions: Option<&Rc<[usize]>>,
        rows: usize,
    ) -> Option<(Vec<usize>, Vec<u32>)> {
        let local = positions.map_or(rows, |p| p.len());
        let full = |validity: Option<(&[u64], usize)>| {
            validity.is_none_or(|(bits, offset)| {
                positions.is_none() && Bits::range(bits, offset, offset + local, true)
            })
        };
        let parts: Vec<Part> = parts
            .iter()
            .filter_map(|part| match *part {
                Part::Bits(bits, offset, validity) if positions.is_none() && full(validity) => {
                    let constant = Bits::range(bits, offset, offset + local, true)
                        || Bits::range(bits, offset, offset + local, false);
                    (!constant).then_some(Part::Bits(bits, offset, None))
                }
                Part::Codes(codes, size, validity) if full(validity) => {
                    Some(Part::Codes(codes, size, None))
                }
                Part::Codes(codes, size, validity) => Some(Part::Codes(codes, size, validity)),
                Part::Bits(bits, offset, validity) => Some(Part::Bits(bits, offset, validity)),
            })
            .collect();
        let parts = parts.as_slice();
        let mut strides = Vec::with_capacity(parts.len());
        let mut size = 1u64;
        for part in parts {
            let width = match part {
                Part::Codes(_, size, _) => *size as u64 + 1,
                Part::Bits(..) => 3,
            };
            strides.push(size);
            size = size.checked_mul(width)?;
        }
        let mut keys = vec![0u64; local];
        for (part, stride) in parts.iter().zip(&strides) {
            let validity = match part {
                Part::Codes(_, _, validity) | Part::Bits(_, _, validity) => *validity,
            };
            let valid =
                |row: usize| validity.is_none_or(|(bits, offset)| Bits::get(bits, offset + row));
            let code = |row: usize, code: i32| match valid(row) {
                true => u64::try_from(code).map_or(0, |k| k + 1),
                false => 0,
            };
            match part {
                Part::Codes(codes, ..)
                    if positions.is_none() && validity.is_none() && codes.len() >= local =>
                {
                    for (key, &code) in keys.iter_mut().zip(codes.iter()) {
                        *key += (code.max(-1) + 1) as u64 * stride;
                    }
                }
                Part::Codes(codes, ..) if positions.is_none() && codes.len() >= local => {
                    let valid = validity.map_or_else(
                        || Bits::ones(local),
                        |(bits, offset)| Bits::window(bits, offset, local),
                    );
                    for ((at, key), &code) in keys.iter_mut().enumerate().zip(codes.iter()) {
                        let live = (valid[at >> 6] >> (at & 63)) & 1;
                        *key += (code.max(-1) + 1) as u64 * live * stride;
                    }
                }
                Part::Codes(codes, ..) => {
                    for (at, key) in keys.iter_mut().enumerate() {
                        let row = positions.map_or(at, |p| p[at]);
                        *key += code(row, codes.get(row).copied().unwrap_or(-1)) * stride;
                    }
                }
                Part::Bits(bits, offset, None) if positions.is_none() => {
                    for (at, key) in keys.iter_mut().enumerate() {
                        let row = offset + at;
                        *key += (((bits[row >> 6] >> (row & 63)) & 1) + 1) * stride;
                    }
                }
                Part::Bits(bits, offset, _) => {
                    for (at, key) in keys.iter_mut().enumerate() {
                        let row = positions.map_or(at, |p| p[at]);
                        *key += code(row, i32::from(Bits::get(bits, offset + row))) * stride;
                    }
                }
            }
        }
        if size <= 4096 {
            let mut table = vec![u32::MAX; size as usize];
            let mut reps = Vec::new();
            let mut ids = vec![0u32; local];
            for ((at, &key), id) in keys.iter().enumerate().zip(ids.iter_mut()) {
                let entry = table.get_mut(key as usize)?;
                if *entry == u32::MAX {
                    *entry = reps.len() as u32;
                    reps.push(positions.map_or(at, |p| p[at]));
                    if reps.len() * 4 > local {
                        return None;
                    }
                }
                *id = *entry;
            }
            return Some((reps, ids));
        }
        let slot =
            |key: u64, mask: usize| (key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 32) as usize & mask;
        let mut table = vec![(u64::MAX, u32::MAX); 64];
        let mut mask = table.len() - 1;
        let mut reps = Vec::new();
        let mut ids = vec![0u32; local];
        let mut last = (u64::MAX, u32::MAX);
        for ((at, &key), id) in keys.iter().enumerate().zip(ids.iter_mut()) {
            if last.1 != u32::MAX && last.0 == key {
                *id = last.1;
                continue;
            }
            let mut at_slot = slot(key, mask);
            while table[at_slot].1 != u32::MAX && table[at_slot].0 != key {
                at_slot = (at_slot + 1) & mask;
            }
            if table[at_slot].1 == u32::MAX {
                table[at_slot] = (key, reps.len() as u32);
                reps.push(positions.map_or(at, |p| p[at]));
                if reps.len() * 4 > local {
                    return None;
                }
                if reps.len() * 2 > table.len() {
                    let grown = table.len() * 2;
                    let old = std::mem::replace(&mut table, vec![(u64::MAX, u32::MAX); grown]);
                    mask = grown - 1;
                    for entry in old.into_iter().filter(|entry| entry.1 != u32::MAX) {
                        let mut into = slot(entry.0, mask);
                        while table[into].1 != u32::MAX {
                            into = (into + 1) & mask;
                        }
                        table[into] = entry;
                    }
                    at_slot = slot(key, mask);
                    while table[at_slot].0 != key {
                        at_slot = (at_slot + 1) & mask;
                    }
                }
            }
            last = table[at_slot];
            *id = last.1;
        }
        Some((reps, ids))
    }
}
