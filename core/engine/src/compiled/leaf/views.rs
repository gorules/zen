use super::{Array, Bits, Items, Leaf, Literal, Records, Store};
use std::cell::OnceCell;
use std::rc::Rc;
use zen_expression::context::Timezone;
use zen_expression::lane::{Column, Values};
use zen_expression::{DateValue, Variable};

#[derive(Debug)]
pub(crate) struct Picked<'a> {
    pub(super) source: Leaf<'a>,
    pub(super) positions: Rc<[usize]>,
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
    pub(crate) fn parts(&self) -> (&Leaf<'a>, &Rc<[usize]>) {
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
    pub(super) inner: Leaf<'a>,
    pub(super) positions: Rc<[usize]>,
    pub(super) rows: usize,
    pub(super) dense: OnceCell<Leaf<'a>>,
}

#[derive(Debug)]
pub(crate) struct Templated {
    pub(super) codes: Rc<[i32]>,
    pub(super) templates: Rc<[Literal]>,
    pub(super) valid: Vec<u64>,
    dense: OnceCell<Rc<[Variable]>>,
}

impl Templated {
    pub fn leaf<'a>(codes: Rc<[i32]>, templates: Rc<[Literal]>) -> Leaf<'a> {
        let valid = Bits::of(codes.len(), |row| {
            usize::try_from(codes[row])
                .ok()
                .and_then(|code| templates.get(code))
                .is_some_and(|literal| !matches!(literal, Literal::Null))
        });
        Leaf::Templated(Rc::new(Templated {
            codes,
            templates,
            valid,
            dense: OnceCell::new(),
        }))
    }

    pub(super) fn template(&self, row: usize) -> Option<&Literal> {
        let code = usize::try_from(*self.codes.get(row)?).ok()?;
        self.templates
            .get(code)
            .filter(|literal| !matches!(literal, Literal::Null))
    }

    pub(super) fn get(&self, row: usize) -> Variable {
        self.template(row).map_or(Variable::Null, Literal::variable)
    }

    pub(super) fn equals(&self, row: usize, value: &Variable) -> bool {
        match self.template(row) {
            Some(literal) => literal.equals(value),
            None => matches!(value, Variable::Null),
        }
    }

    pub(super) fn mapped<'a>(&self, rows: impl Iterator<Item = usize>) -> Leaf<'a> {
        Templated::leaf(
            rows.map(|row| self.codes.get(row).copied().unwrap_or(-1))
                .collect(),
            self.templates.clone(),
        )
    }

    pub(super) fn dense(&self) -> &Rc<[Variable]> {
        self.dense
            .get_or_init(|| (0..self.codes.len()).map(|row| self.get(row)).collect())
    }
}

pub(crate) trait Dating {
    fn convert(&self, value: &Variable) -> Option<Variable>;

    fn within(&self, field: &str) -> Option<Rc<dyn Dating>>;

    fn zone(&self) -> Option<Timezone>;
}

pub(crate) struct Dated<'a> {
    raw: Leaf<'a>,
    len: usize,
    dating: Rc<dyn Dating>,
    dense: OnceCell<Leaf<'a>>,
    marks: OnceCell<Vec<u64>>,
    instants: OnceCell<Option<(Leaf<'a>, Option<Vec<u64>>)>>,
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
            marks: OnceCell::new(),
            instants: OnceCell::new(),
        }))
    }

    pub fn raw(&self) -> &Leaf<'a> {
        &self.raw
    }

    pub fn settled(&self) -> bool {
        self.dense.get().is_some()
    }

    pub fn get(&self, row: usize) -> Variable {
        if let Some(dense) = self.dense.get() {
            return dense.get(row);
        }
        let value = self.raw.get(row);
        self.dating.convert(&value).unwrap_or(value)
    }

    pub fn marks(&self) -> &[u64] {
        let dense = self.dense();
        self.marks.get_or_init(|| match dense {
            Leaf::Records(records) => Bits::of(self.len, |row| {
                records.range(row).is_some_and(|(a, b)| {
                    records.fields().iter().any(|(_, leaf, _)| match leaf {
                        Leaf::Dated(dated) => (a..b).any(|item| Bits::get(dated.marks(), item)),
                        _ => false,
                    })
                })
            }),
            _ => Vec::new(),
        })
    }

    pub fn instants(&self, rows: Option<&[usize]>) -> Option<&Leaf<'a>> {
        let (leaf, odd) = self
            .instants
            .get_or_init(|| {
                let zone = self.dating.zone()?;
                let column = self.raw.column();
                let mut valid = self.raw.validity(self.len);
                Bits::trim(&mut valid, self.len);
                let mut odd: Option<Vec<u64>> = None;
                let dates: Vec<_> = DateValue::reading(zone, |read| {
                    let parse = |row| {
                        Bits::get(&valid, row).then_some(())?;
                        let date = column.text(row).and_then(|text| read(text.as_bytes()));
                        if date.is_none() {
                            let odd = odd.get_or_insert_with(|| vec![0; valid.len()]);
                            Bits::set(odd, row, true);
                        }
                        date
                    };
                    (0..self.len).map(parse).collect()
                });
                for (word, odd) in valid.iter_mut().zip(odd.iter().flatten()) {
                    *word &= !odd;
                }
                let dates = Array::parts(Store::Date(dates), Some(valid), self.len);
                Some((Leaf::typed(dates), odd))
            })
            .as_ref()?;
        let clean = odd.as_ref().is_none_or(|odd| {
            rows.is_some_and(|rows| !rows.iter().any(|&row| Bits::get(odd, row)))
        });
        clean.then_some(leaf)
    }

    pub fn within(&self, field: &str) -> Option<Rc<dyn Dating>> {
        self.dating.within(field)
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
            .map(
                |(name, leaf, present)| match self.dating.within(name.as_str()) {
                    Some(dating) => {
                        dated = true;
                        (name, Dated::leaf(leaf, count, dating), present)
                    }
                    None => (name, leaf, present),
                },
            )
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
            let mut marks = vec![0u64; self.len.div_ceil(64)];
            let mut changed = false;
            let values: Vec<Variable> = (0..self.len)
                .map(|row| {
                    let value = self.raw.get(row);
                    match self.dating.convert(&value) {
                        Some(next) => {
                            changed = true;
                            Bits::on(&mut marks, row);
                            next
                        }
                        None => value,
                    }
                })
                .collect();
            let _ = self.marks.set(marks);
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
