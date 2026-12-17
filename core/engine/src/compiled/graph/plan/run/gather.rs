use super::store::View;
use super::Run;
use crate::compiled::leaf::{Array, Bits, ColumnBuilder, Dict, Leaf, Literal, Store as Buffer};
use rust_decimal::Decimal;
use std::rc::Rc;
use zen_expression::lane::{Column, Dictionary, Kind, Values};
use zen_expression::Variable;

impl<'a> Run<'_, 'a> {
    pub(super) fn coded_gather<'v>(
        rows: usize,
        views: &'v [Option<View<'v>>],
        located: &dyn Fn(usize) -> Option<(usize, &'v Column<'v>, usize)>,
    ) -> Option<Array> {
        let mut unique: Vec<&Rc<Dict>> = Vec::new();
        let mut slot = Vec::with_capacity(views.len());
        for view in views {
            match view {
                None => slot.push(0),
                Some(view) => {
                    let dict = view.dict?;
                    let index = match unique.iter().position(|d| Rc::ptr_eq(d, dict)) {
                        Some(index) => index,
                        None => {
                            unique.push(dict);
                            unique.len() - 1
                        }
                    };
                    slot.push(index);
                }
            }
        }
        let (dict, bases) = Dict::concat(&unique)?;
        let mut valid = vec![0u64; rows.div_ceil(64)];
        let codes: Rc<[i32]> = (0..rows)
            .map(|row| {
                let Some((g, view, at)) = located(row) else {
                    return -1;
                };
                match view.code(at) {
                    Some(code) => {
                        Bits::on(&mut valid, row);
                        code as i32 + bases[slot[g]]
                    }
                    None => -1,
                }
            })
            .collect();
        Some(Array::coded_with(codes, dict, valid))
    }

    pub(super) fn coalesced(column: &Column, value: &Literal, rows: usize) -> Array {
        let typed = match value {
            Literal::Num(n) => Literal::Num(*n).scaled().and_then(|fill| {
                let (mut mant, mut scale) = (vec![0i64; rows], vec![0u8; rows]);
                for row in 0..rows {
                    let (m, s) = match column.valid(row) {
                        false => fill,
                        true => column.parts(row)?,
                    };
                    mant[row] = m;
                    scale[row] = s;
                }
                Some(Array::parts(Buffer::Scaled { mant, scale }, None, rows))
            }),
            Literal::Str(fill) => {
                let mut offsets = Vec::with_capacity(rows + 1);
                let mut data = String::new();
                offsets.push(0i32);
                let mut ok = true;
                for row in 0..rows {
                    match column.valid(row) {
                        false => data.push_str(fill),
                        true => match column.text(row) {
                            Some(text) => data.push_str(text),
                            None => {
                                ok = false;
                                break;
                            }
                        },
                    }
                    offsets.push(data.len() as i32);
                }
                ok.then(|| Array::parts(Buffer::Text { offsets, data }, None, rows))
            }
            Literal::Bool(fill) => {
                let mut ok = true;
                let bits = Bits::of(rows, |row| match column.valid(row) {
                    false => *fill,
                    true => column.boolean(row).unwrap_or_else(|| {
                        ok = false;
                        false
                    }),
                });
                ok.then(|| Array::parts(Buffer::Bool(bits), None, rows))
            }
            _ => None,
        };
        typed.unwrap_or_else(|| {
            let mut builder = ColumnBuilder::with_capacity(rows);
            for row in 0..rows {
                match column.valid(row) {
                    true => builder.push_cell(column, row),
                    false => builder.push_literal(value),
                }
            }
            builder.finish()
        })
    }

    fn selected(a: &Column, b: &Column, take: &[u64], rows: usize) -> Option<Array> {
        let numeric = |column: &Column| {
            matches!(
                column.values,
                Values::Scaled { .. }
                    | Values::I64(_)
                    | Values::Dict {
                        values: Dictionary::Scaled { .. },
                        ..
                    }
            ) || (0..rows).all(|row| !column.valid(row))
        };
        if !numeric(a) || !numeric(b) {
            return None;
        }
        let (mut mant, mut scale) = (vec![0i64; rows], vec![0u8; rows]);
        let mut valid = vec![0u64; rows.div_ceil(64)];
        for row in 0..rows {
            let source = match Bits::get(take, row) {
                true => b,
                false => a,
            };
            if !source.valid(row) {
                continue;
            }
            let (m, s) = source.parts(row)?;
            mant[row] = m;
            scale[row] = s;
            Bits::on(&mut valid, row);
        }
        Some(Array::parts(
            Buffer::Scaled { mant, scale },
            Some(valid),
            rows,
        ))
    }

    pub(super) fn typed_gather<'c>(
        rows: usize,
        family: Option<u8>,
        cell: &dyn Fn(usize) -> Option<(&'c Column<'c>, usize)>,
    ) -> Option<Array> {
        let mut valid = vec![0u64; rows.div_ceil(64)];
        match family? {
            0 => {
                let (mut mant, mut scale) = (vec![0i64; rows], vec![0u8; rows]);
                for row in 0..rows {
                    let Some((view, at)) = cell(row) else {
                        continue;
                    };
                    if let Some((m, s)) = view.parts(at) {
                        mant[row] = m;
                        scale[row] = s;
                        Bits::on(&mut valid, row);
                    }
                }
                Some(Array::parts(
                    Buffer::Scaled { mant, scale },
                    Some(valid),
                    rows,
                ))
            }
            1 => {
                let mut bits = vec![0u64; rows.div_ceil(64)];
                for row in 0..rows {
                    if let Some(b) = cell(row).and_then(|(view, at)| view.boolean(at)) {
                        Bits::set(&mut bits, row, b);
                        Bits::on(&mut valid, row);
                    }
                }
                Some(Array::parts(Buffer::Bool(bits), Some(valid), rows))
            }
            2 => {
                let mut offsets = Vec::with_capacity(rows + 1);
                let mut data = String::new();
                offsets.push(0i32);
                for row in 0..rows {
                    if let Some(text) = cell(row).and_then(|(view, at)| view.text(at)) {
                        data.push_str(text);
                        Bits::on(&mut valid, row);
                    }
                    offsets.push(data.len() as i32);
                }
                Some(Array::parts(
                    Buffer::Text { offsets, data },
                    Some(valid),
                    rows,
                ))
            }
            _ => None,
        }
    }

    pub(super) fn pick(&self, a: Leaf<'a>, b: Leaf<'a>, take: Rc<[u64]>) -> Leaf<'a> {
        if Bits::none(&take) {
            return a;
        }
        if Rc::ptr_eq(&take, &self.store.ones) || *take == *self.store.ones {
            return b;
        }
        Self::chosen(&a, &b, &take, self.store.rows)
    }

    pub(super) fn settled(a: &Leaf<'a>, b: &Leaf<'a>, take: Rc<[u64]>, rows: &[u64]) -> Rc<[u64]> {
        let mut rows = rows.to_vec();
        Bits::and(&mut rows, &take);
        let Some(restated) = Self::restatements(a, b, &rows) else {
            return take;
        };
        let mut kept = take.to_vec();
        for row in Bits::rows(&restated) {
            Bits::set(&mut kept, row, false);
        }
        Rc::from(kept)
    }

    pub(super) fn restatements(a: &Leaf<'a>, b: &Leaf<'a>, rows: &[u64]) -> Option<Vec<u64>> {
        if Bits::none(rows) || a.aliases(b) {
            return None;
        }
        let (x, y) = (a.column().resolved(), b.column().resolved());
        if !Self::settles(&x, &y) {
            return None;
        }
        let pairs = Self::pairs(&x, &y);
        if pairs
            .as_ref()
            .is_some_and(|(_, cells)| !cells.contains(&true))
        {
            return None;
        }
        let restated = |row: usize| match &pairs {
            Some((width, cells)) => {
                x.valid(row)
                    && y.valid(row)
                    && x.code(row)
                        .zip(y.code(row))
                        .and_then(|(c, d)| cells.get(c * width + d))
                        .is_some_and(|cell| *cell)
            }
            None => Self::restated(&x, row, &y, row),
        };
        let mut found: Option<Vec<u64>> = None;
        for row in Bits::rows(rows) {
            if restated(row) {
                Bits::set(found.get_or_insert_with(|| vec![0; rows.len()]), row, true);
            }
        }
        found
    }

    fn numeric(column: &Column) -> bool {
        match column.values {
            Values::Any(values) => values
                .iter()
                .any(|value| matches!(value, Variable::Number(_))),
            Values::Struct { .. } | Values::List { .. } => false,
            Values::Dict { values, .. } => Self::numeric(&values.column()),
            _ => column.kind() == Kind::Num,
        }
    }

    fn arrays(column: &Column) -> bool {
        match column.values {
            Values::Any(values) => values.iter().any(|v| matches!(v, Variable::Array(_))),
            Values::List { .. } => true,
            Values::Dict { values, .. } => Self::arrays(&values.column()),
            _ => false,
        }
    }

    pub(super) fn settles(x: &Column, y: &Column) -> bool {
        (Self::arrays(x) && Self::arrays(y))
            || Self::numeric(x)
                && Self::numeric(y)
                && match (x.values, y.values) {
                    (Values::I64(_), Values::I64(_)) => false,
                    (Values::Scaled { scale: p, .. }, Values::Scaled { scale: q, .. }) => p != q,
                    _ => true,
                }
    }

    fn pairs(x: &Column, y: &Column) -> Option<(usize, Vec<bool>)> {
        let (Values::Dict { values: p, .. }, Values::Dict { values: q, .. }) = (x.values, y.values)
        else {
            return None;
        };
        let (p, q) = (p.column(), q.column());
        let (n, m) = (p.len(), q.len());
        (n * m <= 256).then(|| {
            let cells = (0..n * m)
                .map(|k| Self::restated(&p, k / m, &q, k % m))
                .collect();
            (m, cells)
        })
    }

    pub(super) fn restated(a: &Column, i: usize, b: &Column, j: usize) -> bool {
        if !a.valid(i) || !b.valid(j) {
            return false;
        }
        // An equal list keeps the original elements, including decimal scales.
        if matches!(a.values, Values::List { .. })
            || matches!(a.values, Values::Any(v) if matches!(v.get(i), Some(Variable::Array(_))))
        {
            return a.variable(i) == b.variable(j);
        }
        match (Self::form(a, i), Self::form(b, j)) {
            (Some((m, s, x)), Some((n, t, y))) => {
                (s != t || x != y) && Self::same_number((m, s), (n, t))
            }
            _ => false,
        }
    }

    #[inline]
    fn form(column: &Column, row: usize) -> Option<(i128, u32, bool)> {
        let decimal = |d: &Decimal| (d.mantissa(), d.scale(), d.is_sign_negative());
        match column.values {
            Values::Scaled { mant, scale } => {
                let m = *mant.get(row)?;
                Some((m.into(), (*scale.get(row)?).into(), m < 0))
            }
            Values::I64(values) => values.get(row).map(|n| ((*n).into(), 0, *n < 0)),
            Values::Dec(values) => values.get(row).map(decimal),
            Values::Any(values) => match values.get(row)? {
                Variable::Number(n) => Some(decimal(n)),
                _ => None,
            },
            _ => column.number(row).as_ref().map(decimal),
        }
    }

    fn same_number((m, s): (i128, u32), (n, t): (i128, u32)) -> bool {
        let (low, high, gap) = match s.cmp(&t) {
            std::cmp::Ordering::Less => (m, n, t - s),
            std::cmp::Ordering::Greater => (n, m, s - t),
            std::cmp::Ordering::Equal => return m == n,
        };
        10i128
            .checked_pow(gap)
            .and_then(|factor| low.checked_mul(factor))
            .is_some_and(|value| value == high)
    }

    pub(super) fn chosen(a: &Leaf<'a>, b: &Leaf<'a>, take: &[u64], rows: usize) -> Leaf<'a> {
        let (a, b) = (a.column(), b.column());
        let array = Self::selected(&a, &b, take, rows).unwrap_or_else(|| {
            let mut builder = ColumnBuilder::with_capacity(rows);
            for row in 0..rows {
                match Bits::get(take, row) {
                    true => builder.push_cell(&b, row),
                    false => builder.push_cell(&a, row),
                }
            }
            builder.finish()
        });
        Leaf::typed(array)
    }
}
