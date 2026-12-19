use super::{Bits, Items, Leaf, Records};
use crate::compiled::core::list::Positions;
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::lane::{Column, Values};
use zen_expression::Variable;

// Unlike Records, the immediate child of this list is a single value
// (possibly another list). Consumers can open it without decoding cells.
#[derive(Debug)]
pub(crate) struct List<'a> {
    pub child: Leaf<'a>,
    pub offsets: Rc<[i32]>,
    pub valid: Rc<[u64]>,
    dense: OnceCell<Vec<Variable>>,
}

impl<'a> List<'a> {
    pub fn leaf(child: Leaf<'a>, offsets: Rc<[i32]>, valid: Rc<[u64]>) -> Leaf<'a> {
        Leaf::List(Rc::new(Self {
            child,
            offsets,
            valid,
            dense: OnceCell::new(),
        }))
    }

    pub fn range(&self, row: usize) -> Option<(usize, usize)> {
        Bits::get(&self.valid, row)
            .then(|| (self.offsets[row] as usize, self.offsets[row + 1] as usize))
    }

    pub fn get(&self, row: usize) -> Variable {
        match self.range(row) {
            Some((a, b)) => Variable::from_array((a..b).map(|i| self.child.get(i)).collect()),
            None => Variable::Null,
        }
    }

    pub(super) fn dense(&self) -> &[Variable] {
        self.dense.get_or_init(|| {
            let rows = self.offsets.len() - 1;
            crate::compiled::census::Census::domain(
                "list dense cells",
                rows,
                size_of::<Variable>(),
            );
            (0..rows).map(|row| self.get(row)).collect()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Picked<'a> {
    pub(super) source: Leaf<'a>,
    pub(super) positions: Positions,
    pub(super) codes: OnceCell<Option<Rc<[i32]>>>,
    pub(super) validity: OnceCell<Rc<[u64]>>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Stitched<'a> {
    pub(super) sources: Vec<Leaf<'a>>,
    pub(super) located: Rc<[(usize, usize)]>,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Input<'a> {
    pub column: Column<'a>,
    pub rows: usize,
    pub(super) valued: OnceCell<Vec<u64>>,
}

#[derive(Debug)]
pub(crate) struct Masked<'a> {
    pub(super) inner: Leaf<'a>,
    pub(super) mask: Rc<[u64]>,
    pub(super) bits: OnceCell<Rc<[u64]>>,
}

impl<'a> Picked<'a> {
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Positions) {
        (&self.source, &self.positions)
    }
}

impl<'a> Masked<'a> {
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Rc<[u64]>) {
        (&self.inner, &self.mask)
    }

    pub(super) fn bits(&self) -> &Rc<[u64]> {
        self.bits.get_or_init(|| {
            let rows = self.inner.len();
            let mut bits = self.inner.validity(rows);
            bits.iter_mut()
                .zip(self.mask.iter())
                .for_each(|(b, m)| *b &= m);
            bits.iter_mut().skip(self.mask.len()).for_each(|b| *b = 0);
            bits.into()
        })
    }
}

#[derive(Debug)]
pub(crate) struct Scattered<'a> {
    pub(super) present: OnceCell<Vec<u64>>,
    pub(super) inner: Leaf<'a>,
    pub(super) positions: Rc<[usize]>,
    pub(super) rows: usize,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

pub(crate) trait Dating {
    fn convert(&self, value: &Variable) -> Option<Variable>;

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>>;
}

pub(crate) struct Dated<'a> {
    raw: Leaf<'a>,
    len: usize,
    dating: Rc<dyn Dating>,
    dense: OnceCell<Leaf<'a>>,
}

impl std::fmt::Debug for Dated<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dated")
            .field("raw", &self.raw)
            .field("len", &self.len)
            .finish()
    }
}

impl<'a> Dated<'a> {
    pub fn leaf(raw: Leaf<'a>, len: usize, dating: Rc<dyn Dating>) -> Leaf<'a> {
        Leaf::Dated(Rc::new(Dated {
            raw,
            len,
            dating,
            dense: OnceCell::new(),
        }))
    }

    pub fn raw(&self) -> &Leaf<'a> {
        &self.raw
    }

    pub fn get(&self, row: usize) -> Variable {
        if let Some(dense) = self.dense.get() {
            return dense.get(row);
        }
        let value = self.raw.get(row);
        self.dating.convert(&value).unwrap_or(value)
    }

    fn listed(&self) -> Option<Leaf<'a>> {
        let items = self.raw.items()?;
        let Items::Input { column, .. } = &items else {
            return None;
        };
        let Values::List { offsets, child } = column.values else {
            return None;
        };
        if child.column().validity.is_some() {
            return None;
        }
        let count = items.count();
        let mut dated = false;
        let fields = items
            .fields()?
            .into_iter()
            .map(|(name, leaf, present)| {
                let value = match self.dating.within(name.as_str()) {
                    Some(dating) => {
                        dated = true;
                        Dated::leaf(leaf, count, dating)
                    }
                    None => leaf,
                };
                let path = zen_types::path::DotPath::escape(name.as_str());
                (
                    zen_types::symbol::Symbol::from(path.as_ref()),
                    value,
                    present,
                )
            })
            .collect();
        if !dated {
            return None;
        }
        let offsets = offsets.get(..=self.len)?.to_vec();
        let valid = Bits::of(self.len, |row| items.range(row).is_some());
        Some(Leaf::Records(Rc::new(Records::new(
            self.len, offsets, valid, fields, None,
        ))))
    }

    pub fn dense(&self) -> &Leaf<'a> {
        self.dense.get_or_init(|| {
            if let Some(listed) = self.listed() {
                return listed;
            }
            let mut changed = false;
            let values: Vec<Variable> = (0..self.len)
                .map(|row| {
                    let value = self.raw.get(row);
                    match self.dating.convert(&value) {
                        Some(next) => {
                            changed = true;
                            next
                        }
                        None => value,
                    }
                })
                .collect();
            if !changed {
                return self.raw.clone();
            }
            let any = Leaf::Any(values.into());
            let mut validity = self.raw.validity(self.len);
            Bits::trim(&mut validity, self.len);
            let valid = validity
                .iter()
                .map(|w| w.count_ones() as usize)
                .sum::<usize>();
            match valid == self.len {
                true => any,
                false => Leaf::masked(any, &validity.into()),
            }
        })
    }
}
