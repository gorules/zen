//! Whatever looks at one row at a time: single results, and operations whose
//! operands have no common type.
use super::*;
use crate::lane::builtins::{Arg, Items};
use crate::variable::VariableMap;
use rust_decimal::prelude::ToPrimitive;
use smallvec::SmallVec;
use zen_types::view::rows::ByRow;

impl<'a> Vector<'a> {
    pub(super) fn cell(&self, b: &Bound<'_, 'a>, i: usize) -> Cell<'a> {
        match self.location {
            Location::Filtered => {
                let picked = self.filtered();
                let export = || {
                    let mut out = Output::new();
                    picked.export(b, &mut out);
                    out
                };
                picked.cached.get_or_init(export).at(i)
            }
            Location::Input(s) => b.direct(s, i),
            Location::Constant => self.literal.clone(),
            Location::Dates => Variable::Dynamic(Rc::new(self.dates[i].clone())).into(),
            Location::Buffer => self.output.at(i),
        }
    }
}

impl<'a> Runner<'a> {
    pub fn one(&mut self, b: &Bound<'_, 'a>) -> std::result::Result<Cell<'a>, IsolateError> {
        assert_eq!(b.len(), 1);
        let mut out = Output::new();
        self.run(b, &mut out);
        match self.faults.failed(0) {
            true => Err(self.faults.errors.swap_remove(self.faults.rows[0] - 1)),
            false => Ok(out.at(0)),
        }
    }
    /// One cell of an operation without a columnar body for its operands.
    pub(super) fn scalar(&mut self, b: &Bound<'_, 'a>, op: &Op, row: usize) -> Result<Cell<'a>> {
        let vectors = &self.vectors;
        let get = |r: Reg| vectors[r.index()].cell(b, row);
        self.captured.0.clear();
        Ok(match op {
            Op::PointerError => {
                return Err(Kernel::error("Pointer", "Scope depth 0 out of bounds"));
            }
            Op::Neg(a) => Cell::Number(
                -get(*a)
                    .number()
                    .ok_or_else(|| Kernel::unsupported("Negate"))?,
            ),
            Op::Binary(op, x, y) => Kernel::binary(*op, &get(*x), &get(*y), self.timezone)?,
            Op::Fetch(list, key) => {
                let key = get(*key);
                let at = key.number().and_then(|n| n.to_usize());
                match (vectors[list.index()].location, at) {
                    (Location::Input(s), Some(at)) => b.element(s, row, at),
                    _ => None,
                }
                .map_or_else(|| Kernel::fetch(&get(*list), &key), Ok)?
            }
            Op::Interval(l, r, a, c) => Kernel::interval(*l, *r, &get(*a), &get(*c))?,
            Op::LastIndex(a) => {
                let len = Items::len(&Arg::Fixed(&get(*a)));
                Cell::Number((len.map_err(|e| Kernel::error("Len", e))? - 1).into())
            }
            Op::Slice(a, f, t) => Kernel::slice(&get(*a), &get(*f), &get(*t))?,
            Op::Array(args) => {
                let items = args.iter().map(|r| self.captured.take(&get(*r)));
                Variable::from_array(items.collect()).into()
            }
            Op::Object(pairs) => {
                let mut map = VariableMap::with_capacity(pairs.len());
                for (k, v) in pairs.iter().rev() {
                    let key = get(*k);
                    let key = key.text();
                    let key = key.ok_or_else(|| Kernel::error("Object", "Unexpected key value"))?;
                    map.insert(key.into(), self.captured.take(&get(*v)));
                }
                Variable::from_object(map).into()
            }
            Op::Overlay(over) => {
                let (base, maybe) = (get(over.base.0), over.base.1);
                let absent = maybe && matches!(base, Cell::Missing);
                if over.fixed && !base.is_record() && !absent {
                    return Ok(base);
                }
                let record = base.materialize().as_object();
                let mut record = record.unwrap_or_default();
                let map = Rc::make_mut(&mut record).get_mut();
                for (key, r, maybe) in &over.fields {
                    let value = get(*r);
                    if !maybe || !matches!(value, Cell::Missing) {
                        map.insert(key.as_str().into(), self.captured.take(&value));
                    }
                }
                Variable::Object(record).into()
            }
            Op::Project(r, steps) => steps.iter().fold(get(*r), |v, s| v.project(s)),
            Op::Given(r) => match get(*r) {
                Cell::Missing => Cell::Null,
                v => v,
            },
            Op::Join(parts) => {
                let mut s = String::new();
                for r in parts {
                    s.push_str(get(*r).text().ok_or_else(|| Kernel::unsupported("Join"))?)
                }
                Variable::String(s.into()).into()
            }
            Op::Call(call, args) | Op::Fold(call, args) => {
                if let Some(evaluation) = b.evaluation.filter(|_| call.draws()) {
                    evaluation.enter(b.origin(row))
                }
                let cells: SmallVec<[Cell; 4]> = args.iter().map(|r| get(*r)).collect();
                let inputs: SmallVec<[Input; 4]> = cells.iter().map(Input::Fixed).collect();
                let env = call.env(b.evaluation.or(self.implicit.as_ref()), &self.scratch);
                match op {
                    Op::Fold(..) => call.row(&[Input::Spread(&inputs)], &env)?,
                    _ => call.row(&inputs, &env)?,
                }
            }
            Op::Within(a, test, op) => Kernel::within(*op, &get(*a), test, self.timezone)?,
            _ => unreachable!("runs by column"),
        })
    }
}

/// Repeated references in one container refer to one object, even when the
/// input came from immutable JSON or columns.
#[derive(Default)]
pub(super) struct Captured<'a>(SmallVec<[(Cell<'a>, Variable); 2]>);
impl<'a> Captured<'a> {
    fn take(&mut self, value: &Cell<'a>) -> Variable {
        if !matches!(
            value,
            Cell::Record(..) | Cell::Json(_) | Cell::List(..) | Cell::Items(..)
        ) {
            return value.materialize();
        }
        if let Some((_, v)) = self.0.iter().find(|(key, _)| key.same_source(value)) {
            return v.clone();
        }
        let v = value.materialize();
        self.0.push((value.clone(), v.clone()));
        v
    }
}
