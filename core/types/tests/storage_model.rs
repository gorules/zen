//! Random operations on a `Storage` and on a plain copy of every value, read
//! back through every route. Set STORAGE_SEED and STORAGE_SEEDS for other runs.
#[path = "support/model.rs"]
mod model;

use model::{Base, Domain, Known, Model, V};
use rust_decimal::Decimal;
use std::cell::RefCell;
use std::ops::Range;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use typed_arena::Arena;
use zen_types::variable::Variable;
use zen_types::view::rows::{ByRow, BySlot, Observe};
use zen_types::view::*;

const KEYS: [&str; 3] = ["a", "b", "c"];
const WIDTH: usize = 12;

struct Random(u64);
impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545F4914F6CDD1D) >> 33) as usize % n
    }
    fn new(seed: u64) -> Self {
        let mut random = Self(seed.wrapping_mul(0x9E3779B97F4A7C15) | 1);
        random.below(1);
        random
    }
    fn one(&mut self, n: usize) -> bool {
        self.below(n) == 0
    }
    fn pick<'t, T>(&mut self, of: &'t [T]) -> &'t T {
        &of[self.below(of.len())]
    }
    fn scalar(&mut self) -> V {
        match self.below(4) {
            0 => V::Bool(self.one(2)),
            1 => V::Text(["x", "yy"][self.below(2)].into()),
            2 => V::Number(Decimal::new(self.below(90) as i64, 1)),
            _ => V::Number(self.below(9).into()),
        }
    }
    fn value(&mut self, depth: usize) -> V {
        match self.below(6) {
            0 => V::Null,
            1 | 2 if depth > 0 => self.record(depth),
            3 if depth > 0 => V::List((0..self.below(3)).map(|_| self.value(depth - 1)).collect()),
            _ => self.scalar(),
        }
    }
    fn record(&mut self, depth: usize) -> V {
        let from = self.below(3);
        let keys = (0..self.below(4)).map(|i| KEYS[(from + i) % 3].to_string());
        V::Record(
            keys.collect::<Vec<_>>()
                .into_iter()
                .map(|k| (k, self.value(depth - 1)))
                .collect(),
        )
    }
    /// Mostly of one type, so that typed columns are common.
    fn values(&mut self) -> Vec<V> {
        let (shape, holes) = (self.below(6), self.below(3));
        let mut one = |_| match shape {
            _ if holes == 0 && self.one(3) => [V::Missing, V::Null][self.below(2)].clone(),
            0 => V::Number(self.below(9).into()),
            1 => self.scalar(),
            2 => self.record(1),
            3 => V::List((0..self.below(3)).map(|_| self.scalar()).collect()),
            4 => V::List((0..self.below(3)).map(|_| self.record(2)).collect()),
            _ => self.value(3),
        };
        (0..WIDTH).map(&mut one).collect()
    }
    fn rows(&mut self) -> Vec<usize> {
        match self.below(3) {
            0 => (0..WIDTH).filter(|_| self.one(2)).collect(),
            1 => (0..WIDTH).filter(|_| !self.one(4)).collect(),
            _ => (0..WIDTH).collect(),
        }
    }
}

#[derive(Clone, Debug)]
struct Each {
    list: Slot,
    rows: Vec<usize>,
    item: Slot,
    result: Slot,
    target: Slot,
}
#[derive(Clone, Debug)]
enum Op {
    Bind(Slot, Vec<V>, u64),
    Write(Slot, Vec<usize>, Vec<V>, u64),
    Copy(Slot, Vec<usize>, Slot),
    Forward(Slot, Slot, Vec<usize>),
    /// Target, prior version and the value written over it.
    Merge(Slot, Option<Slot>, Slot, Vec<usize>, bool),
    /// Items with the row they belong to, in order of arrival.
    Group(Slot, Vec<usize>, Vec<(usize, V)>, bool),
    /// Run the items of a list and publish one of their slots as a list.
    Each(Each, Vec<Op>),
    /// Turn a list into a shared table of its items, as policies do.
    Member(Slot, Slot),
    Lend(Slot, Vec<Op>, bool),
    BindItems(Slot, Slot, Slot),
    Clear(usize),
    Read(u64),
}
impl Op {
    fn random(random: &mut Random, slots: &Slots, recent: &mut Vec<Slot>, depth: usize) -> Self {
        let all: Vec<Slot> = slots.iter().map(|(s, _)| s).collect();
        let scopes: Vec<_> = (all.iter().copied())
            .filter(|&s| matches!(slots[s].step, Step::Scope))
            .collect();
        let fields = |&s: &Slot| !matches!(slots[s].step, Step::Index(_));
        let written: Vec<_> = all.iter().copied().filter(fields).collect();
        let before = recent.clone();
        let near = |random: &mut Random, of: &[Slot]| {
            let known = before.iter().filter(|s| of.contains(s)).copied();
            match known.collect::<Vec<_>>() {
                known if !known.is_empty() && random.one(2) => *random.pick(&known),
                _ => *random.pick(of),
            }
        };
        let slot = near(random, &written);
        recent.push(slot);
        match random.below(if depth < 2 { 24 } else { 18 }) {
            0 | 1 => Self::Bind(slot, random.values(), random.0),
            2..=6 => {
                let mut rows = random.rows();
                if random.one(8) {
                    rows = (0..WIDTH).map(|_| random.below(WIDTH)).collect()
                }
                Self::Write(slot, rows, random.values(), random.0)
            }
            7 => Self::Copy(slot, random.rows(), near(random, &all)),
            8..=10 => {
                let source = near(random, &all[..slot.index().max(1)]);
                Self::Forward(slot, source, random.rows())
            }
            11 | 12 => {
                let prior = (!random.one(4)).then(|| near(random, &all));
                Self::Merge(
                    slot,
                    prior,
                    near(random, &all),
                    random.rows(),
                    random.one(2),
                )
            }
            13..=15 => {
                let (active, records) = (random.rows(), random.one(2));
                let item = |random: &mut Random| match records {
                    true => random.record(1),
                    false => random.value(2),
                };
                let items = (0..random.below(6)).map(|_| (random.below(WIDTH), item(random)));
                Self::Group(slot, active, items.collect(), records)
            }
            16 => Self::Read(random.0),
            17 => match depth {
                0 => Self::Clear(1 + random.below(4)),
                _ => Self::Read(random.0),
            },
            18..=20 => {
                let item = *random.pick(&scopes[1..]);
                let each = Each {
                    list: near(random, &all),
                    rows: random.rows(),
                    item,
                    result: if random.one(2) {
                        item
                    } else {
                        *random.pick(&all)
                    },
                    target: slot,
                };
                recent.extend([each.item, each.result]);
                Self::Each(each, Self::several(random, slots, recent, depth + 1, 4))
            }
            21 | 22 => {
                let item = *random.pick(&scopes[1..]);
                let fields = slots.descendants(item).take(3);
                recent.extend([slot, slot, item].into_iter().chain(fields));
                Self::Member(slot, item)
            }
            _ => Self::Lend(
                slot,
                Self::several(random, slots, recent, depth + 1, 4),
                random.one(2),
            ),
        }
    }
    fn several(
        random: &mut Random,
        slots: &Slots,
        recent: &mut Vec<Slot>,
        depth: usize,
        most: usize,
    ) -> Vec<Self> {
        let mut ops = vec![];
        for _ in 0..1 + random.below(most) {
            let op = Self::random(random, slots, recent, depth);
            if let Self::Each(each, _) = &op
                && random.one(2)
            {
                let again = Each {
                    list: each.target,
                    rows: random.rows(),
                    item: each.result,
                    ..each.clone()
                };
                ops.push(op);
                let inner = Self::several(random, slots, recent, 2, 4);
                ops.push(Self::Each(again, inner));
                continue;
            }
            let Self::Member(list, item) = op else {
                ops.push(op);
                continue;
            };
            if random.one(2) {
                let mut one = |_| V::List((0..random.below(4)).map(|_| random.record(2)).collect());
                let lists = (0..WIDTH).map(&mut one).collect();
                ops.push(Self::Write(list, (0..WIDTH).collect(), lists, random.0))
            }
            ops.push(op);
            let written: Vec<_> = slots
                .iter()
                .filter(|(_, v)| !matches!(v.step, Step::Index(_)))
                .map(|(s, _)| s)
                .collect();
            let all: Vec<_> = slots.iter().map(|(s, _)| s).collect();
            let fields: Vec<_> = slots
                .descendants(item)
                .filter(|&s| matches!(slots[s].step, Step::Field(_)))
                .collect();
            for _ in 0..1 + random.below(6) {
                let mut own = Self::several(random, slots, recent, 2, 3);
                let field = *random.pick(&fields);
                own.push(match random.one(2) {
                    true => Self::Copy(
                        field,
                        random.rows(),
                        if random.one(2) {
                            item
                        } else {
                            *random.pick(&all)
                        },
                    ),
                    false => Self::Write(field, random.rows(), random.values(), random.0),
                });
                ops.push(match random.below(6) {
                    0 | 1 => Self::BindItems(list, *random.pick(&written), *random.pick(recent)),
                    2 => Self::random(random, slots, recent, depth),
                    3 => Self::Copy(*random.pick(&fields), random.rows(), list),
                    _ => Self::Lend(list, own, random.one(3)),
                })
            }
        }
        ops
    }
    /// The same operations with one of them left out or simplified.
    fn shorter(ops: &[Op]) -> Vec<Vec<Op>> {
        let mut found = vec![];
        for (i, op) in ops.iter().enumerate() {
            let mut rest = ops.to_vec();
            rest.remove(i);
            found.push(rest);
            if let Self::Bind(_, values, _) | Self::Write(_, _, values, _) = op {
                for (k, _) in values.iter().enumerate().filter(|(_, v)| v.text() != "1") {
                    let mut all = ops.to_vec();
                    if let Self::Bind(_, values, _) | Self::Write(_, _, values, _) = &mut all[i] {
                        values[k] = V::Number(1.into())
                    }
                    found.push(all)
                }
            }
            if let Self::Each(_, inner) | Self::Lend(_, inner, _) = op {
                for fewer in Self::shorter(inner) {
                    let mut all = ops.to_vec();
                    let (Self::Each(_, inner) | Self::Lend(_, inner, _)) = &mut all[i] else {
                        unreachable!()
                    };
                    *inner = fewer;
                    found.push(all)
                }
            }
        }
        found
    }
}

/// Owns what the inputs of one case borrow.
#[derive(Default)]
struct Inputs<'a> {
    columns: Arena<Column<'a>>,
    records: Arena<Columns<'a>>,
    cells: Arena<Vec<ValueRef<'a>>>,
    json: Arena<Vec<serde_json::Value>>,
    values: Arena<Vec<Variable>>,
    ints: Arena<Vec<i64>>,
    decimals: Arena<Vec<Decimal>>,
    natives: Arena<Native<'a>>,
    scaled: Arena<Vec<i128>>,
    flags: Arena<Vec<bool>>,
    texts: Arena<Vec<&'a str>>,
    text: Arena<String>,
    offsets: Arena<Vec<usize>>,
    /// Values their caller still holds.
    given: RefCell<Vec<(Variable, String)>>,
}
impl<'a> Inputs<'a> {
    fn own(&self, random: &mut Random, v: &V) -> Variable {
        let v = v.variable();
        if random.one(2) {
            let text = V::from(&v).text();
            self.given.borrow_mut().push((v.clone(), text))
        }
        v
    }
    fn cell(&'a self, random: &mut Random, v: &V) -> ValueRef<'a> {
        match (v, random.below(3)) {
            (V::Missing, _) => ValueRef::Missing,
            (V::Record(fields), 0) if fields.is_empty() => ValueRef::EmptyRecord,
            (_, 0) => (&self.json.alloc(vec![v.variable().to_value()])[0]).into(),
            (_, 1) => self.column(random, std::slice::from_ref(v)).at(0),
            _ => self.own(random, v).into(),
        }
    }
    fn wrap(&'a self, random: &mut Random, vs: &[V], hole: fn(&V) -> bool) -> [Column<'a>; 2] {
        let filler = vs.iter().find(|v| !hole(v)).cloned().unwrap_or(V::Null);
        let full = (vs.iter()).map(|v| if hole(v) { filler.clone() } else { v.clone() });
        let inner = self
            .columns
            .alloc(self.column(random, &full.collect::<Vec<_>>()));
        let flags = self.flags.alloc(vs.iter().map(|v| !hole(v)).collect());
        [
            Column::Present(inner, flags),
            Column::Nullable(inner, flags),
        ]
    }
    fn column(&'a self, random: &mut Random, vs: &[V]) -> Column<'a> {
        let all = |test: fn(&V) -> bool| vs.iter().all(test);
        if !all(|v| !matches!(v, V::Missing)) {
            return self.wrap(random, vs, |v| matches!(v, V::Missing))[0];
        }
        let null = |v: &V| matches!(v, V::Null);
        if !all(|v| !matches!(v, V::Null)) && !vs.iter().all(null) && !random.one(3) {
            return self.wrap(random, vs, null)[1];
        }
        let number = |v: &V| match v {
            V::Number(n) => *n,
            _ => Decimal::ZERO,
        };
        match random.below(10) {
            0 => {
                return Column::Json(
                    self.json
                        .alloc(vs.iter().map(|v| v.variable().to_value()).collect()),
                );
            }
            1 => {
                return Column::Any(
                    self.values
                        .alloc(vs.iter().map(|v| self.own(random, v)).collect()),
                );
            }
            2 => {
                return Column::Refs(
                    self.cells
                        .alloc(vs.iter().map(|v| self.own(random, v).into()).collect()),
                );
            }
            3 => {
                let last = vs.len() - 1;
                let entries: Vec<_> = vs.iter().rev().cloned().collect();
                let ids = self
                    .offsets
                    .alloc((0..vs.len()).map(|i| last - i).collect());
                return Column::Dictionary(ids, self.columns.alloc(self.column(random, &entries)));
            }
            _ => {}
        }
        if vs
            .iter()
            .all(|v| matches!(v, V::Number(n) if n.is_integer()))
            && random.one(2)
        {
            let ints = vs.iter().map(|v| number(v).try_into().unwrap());
            return Column::I64(self.ints.alloc(ints.collect()));
        }
        if all(|v| matches!(v, V::Number(_))) {
            if random.one(3) {
                let scaled = vs
                    .iter()
                    .map(|v| (number(v) * Decimal::TEN).try_into().unwrap());
                let buffer = Buffer::Decimal128(self.scaled.alloc(scaled.collect()), 1);
                return Column::Native(self.natives.alloc(buffer.into()));
            }
            return Column::Decimal(self.decimals.alloc(vs.iter().map(number).collect()));
        }
        if all(|v| matches!(v, V::Bool(_))) {
            let flags = vs.iter().map(|v| matches!(v, V::Bool(true)));
            return Column::Bool(self.flags.alloc(flags.collect()));
        }
        if all(|v| matches!(v, V::Text(_))) {
            let texts = vs.iter().map(|v| match v {
                V::Text(text) => self.text.alloc(text.clone()).as_str(),
                _ => unreachable!(),
            });
            let texts = self.texts.alloc(texts.collect());
            if random.one(2) {
                return Column::Text(texts);
            }
            let mut ends = vec![0];
            texts
                .iter()
                .for_each(|t| ends.push(ends[ends.len() - 1] + t.len()));
            return Column::Utf8(self.offsets.alloc(ends), self.text.alloc(texts.concat()));
        }
        if all(|v| matches!(v, V::List(_))) {
            let (offsets, items) = V::spread(vs);
            let items = match items.is_empty() {
                true => Column::I64(&[]),
                false => self.column(random, &items),
            };
            return Column::List(self.offsets.alloc(offsets), self.columns.alloc(items));
        }
        if all(|v| matches!(v, V::Record(_))) {
            let mut record = Columns::new(vs.len());
            for key in KEYS {
                let field: Vec<_> = vs.iter().map(|v| v.field(key)).collect();
                if !field.iter().all(|v| matches!(v, V::Missing)) {
                    record = record.with(key, self.column(random, &field))
                }
            }
            return Column::Struct(self.records.alloc(record));
        }
        Column::Any(
            self.values
                .alloc(vs.iter().map(|v| self.own(random, v)).collect()),
        )
    }
    fn output(
        &'a self,
        random: &mut Random,
        mut out: Box<Output<'a>>,
        vs: &[V],
    ) -> Box<Output<'a>> {
        let cells: Vec<_> = vs.iter().map(|v| self.cell(random, v)).collect();
        let get = |i: usize| cells[i].clone();
        match random.below(6) {
            0 => out.values().extend(cells),
            1 => out.collect_integers(vs.len(), |i| match &vs[i] {
                V::Number(n) if n.is_integer() => Ok((*n).try_into().unwrap()),
                _ => Err(get(i)),
            }),
            2 => out.collect_booleans(vs.len(), |i| match &vs[i] {
                V::Bool(flag) => Ok(*flag),
                _ => Err(get(i)),
            }),
            3 => {
                out.integer_slice(vs.len()).fill(5);
                (0..vs.len()).for_each(|i| out.replace(i, get(i)))
            }
            4 if vs.iter().all(|v| matches!(v, V::List(_))) => {
                let (mut offsets, mut items) = V::spread(vs);
                for at in [items.len(), 0] {
                    if random.one(3) {
                        items.insert(at, V::Null);
                        offsets.iter_mut().filter(|_| at == 0).for_each(|o| *o += 1)
                    }
                }
                let cells: Vec<_> = items.iter().map(|v| self.cell(random, v)).collect();
                let items = out.lists(&offsets);
                items.collect_typed(cells.len(), |i| cells[i].clone())
            }
            _ => out.collect_typed(vs.len(), get),
        }
        out
    }
}

/// Values read earlier, which later writes must leave as they were.
type Held = Rc<RefCell<Vec<(Variable, V)>>>;
struct State<'a> {
    inputs: &'a Inputs<'a>,
    data: Storage<'a>,
    model: Model<'a>,
    spare: Vec<Storage<'a>>,
    eager: bool,
    held: Held,
}
impl<'a> State<'a> {
    fn run(&mut self, ops: &[Op]) {
        for op in ops {
            self.apply(op);
            if self.eager || matches!(op, Op::Read(_)) {
                let seed = if let Op::Read(seed) = op { *seed } else { 7 };
                let mut random = Random::new(seed);
                inspect(&self.data, &self.model, &mut random, self.eager, &self.held)
            }
            for (kept, v) in self.held.borrow().iter() {
                assert_eq!(V::from(kept), *v, "held value")
            }
        }
    }
    /// Run a table, which is locked where others already show its items.
    fn enter(&mut self, data: &mut Storage<'a>, model: &mut Model<'a>, locked: bool, ops: &[Op]) {
        let before = std::mem::replace(&mut model.locked, locked);
        std::mem::swap(data, &mut self.data);
        std::mem::swap(model, &mut self.model);
        if self.model.rows > 0 {
            self.run(ops)
        }
        std::mem::swap(data, &mut self.data);
        std::mem::swap(model, &mut self.model);
        model.locked = before
    }
    fn spare(&mut self) -> Storage<'a> {
        let slots = self.model.slots;
        self.spare.pop().unwrap_or_else(|| Storage::new(slots, 0))
    }
    /// Nothing is kept below a value without fields.
    fn withhold(&mut self, slot: Slot, bare: Vec<usize>) {
        self.data.write(slot, &bare, |_, _| ValueRef::Missing);
        self.model.write(slot, &bare, vec![V::Missing; bare.len()])
    }
    /// None where a caller may not do this.
    fn apply(&mut self, op: &Op) -> Option<()> {
        let n = self.model.rows;
        let slots = self.model.slots;
        let whole: Vec<_> = (0..n).collect();
        let within = |rows: &[usize]| -> Vec<_> {
            let rows = rows.iter().copied();
            rows.filter(|&r| r < n).collect()
        };
        let legal = |test: bool| test.then_some(());
        match op {
            Op::Bind(slot, values, seed) => {
                let values = values.get(..n)?;
                legal(self.model.opens(*slot, &whole) && !self.model.reflects(*slot))?;
                let mut random = Random::new(*seed);
                if random.one(2) {
                    let column = self.inputs.column(&mut random, values);
                    self.data.bind(*slot, column)
                } else {
                    let entries: Vec<_> = values.iter().rev().cloned().collect();
                    let column = self.inputs.column(&mut random, &entries);
                    let rows = self.inputs.offsets.alloc((0..n).rev().collect());
                    self.data.bind_view(*slot, View::from(column).select(rows))
                }
                let values = values.iter().cloned().map(Base::Value);
                self.model.set(*slot, values.collect())
            }
            Op::Write(slot, rows, values, seed) => {
                let rows = within(rows);
                let values: Vec<_> = rows.iter().map(|&r| values[r].clone()).collect();
                let bare = self.model.writes(*slot, &rows)?;
                let present = values.iter().all(|v| !matches!(v, V::Missing));
                legal(present || !self.model.reflects(*slot))?;
                let out = self.data.buffer();
                let out = (self.inputs).output(&mut Random::new(*seed), out, &values);
                self.data.commit(*slot, &rows, out);
                self.model.write(*slot, &rows, values);
                self.withhold(*slot, bare)
            }
            Op::Copy(slot, rows, from) => {
                let rows = within(rows);
                let values = self.model.values(*from, &rows)?;
                let bare = self.model.writes(*slot, &rows)?;
                let present = values.iter().all(|v| !matches!(v, V::Missing));
                legal(present || !self.model.reflects(*slot))?;
                legal(slots.ancestors(*slot).all(|s| s != *from))?;
                self.data.write(*slot, &rows, |data, r| data.at(*from, r));
                self.model.write(*slot, &rows, values);
                self.withhold(*slot, bare)
            }
            Op::Forward(target, source, rows) => {
                let rows = within(rows);
                let above = slots.ancestors(*target).any(|s| s == *source);
                legal(source.index() < target.index() && !above)?;
                legal(self.data.forwards(*target, *source, &rows))?;
                self.model.forward(*target, *source, &rows)?;
                self.data.forward(*target, *source)
            }
            Op::Merge(target, prior, value, rows, handed) => {
                let rows = within(rows);
                self.model.merge(*target, *prior, *value, &rows, *handed)?;
                let origin = prior.filter(|_| *handed);
                self.data
                    .merge_field(*target, *prior, *value, &rows, |data, r| {
                        Some(data.at(origin?, r))
                    })
            }
            Op::Group(slot, active, items, records) => {
                let active = within(active);
                let items = items.iter().filter(|(r, _)| active.contains(r));
                let (parents, items): (Vec<_>, Vec<_>) = items.cloned().unzip();
                let vacant = self.data.vacant(*slot);
                legal(
                    self.model
                        .opens(*slot, if vacant { &whole } else { &active }),
                )?;
                let (inputs, mut random) = (self.inputs, Random::new(3));
                let mut store = |data: &mut Storage<'a>, slot, values: Vec<V>| {
                    let present = |&i: &usize| !matches!(values[i], V::Missing);
                    let rows: Vec<_> = (0..values.len()).filter(present).collect();
                    let values: Vec<_> = rows.iter().map(|&i| values[i].clone()).collect();
                    let out = inputs.output(&mut random, data.buffer(), &values);
                    data.commit(slot, &rows, out)
                };
                let build = |data: &mut Storage<'a>, order: &[usize], fields: &[Slot]| {
                    let items = || order.iter().map(|&i| &items[i]);
                    if !*records {
                        return store(data, Slot::ROOT, items().cloned().collect());
                    }
                    let mut root = data.buffer();
                    root.values().resize(order.len(), ValueRef::EmptyRecord);
                    data.set(Slot::ROOT, root);
                    for (field, key) in fields.iter().zip(KEYS) {
                        store(data, *field, items().map(|v| v.field(key)).collect())
                    }
                };
                self.data.group(*slot, &active, &parents, build);
                let list = |&r: &usize| {
                    let own = parents.iter().zip(&items).filter(|(p, _)| **p == r);
                    V::List(own.map(|(_, v)| v.clone()).collect())
                };
                if vacant {
                    let row = |r| {
                        if active.contains(r) {
                            list(r)
                        } else {
                            V::Missing
                        }
                    };
                    let rows = whole.iter().map(|r| Base::Value(row(r)));
                    self.model.set(*slot, rows.collect())
                } else {
                    self.model
                        .write(*slot, &active, active.iter().map(list).collect())
                }
            }
            Op::Each(each, ops) => return self.each(each, ops),
            Op::Member(source, item) => {
                let values = self.model.values(*source, &whole)?;
                legal(self.model.opens(*source, &whole) && self.model.private())?;
                return self.member(*source, *item, values);
            }
            Op::Lend(slot, ops, unshare) => {
                let d = self.model.domain(*slot)?;
                self.data.lists(*slot)?;
                let (mut data, mut model) = (self.spare(), Model::new(slots, 0));
                self.data.exchange_list(*slot, &mut data);
                std::mem::swap(&mut model, &mut self.model.domains[d].model);
                self.enter(&mut data, &mut model, self.model.locked, ops);
                if *unshare && !data.escaped() {
                    data.unshare();
                    model.shared = None
                }
                self.data.exchange_list(*slot, &mut data);
                self.model.domains[d].model = model;
                self.spare.push(data)
            }
            Op::BindItems(list, slot, source) => {
                let Domain { model, parents, id } =
                    &self.model.domains[self.model.domain(*list)?];
                let items: Vec<_> = (0..model.rows).collect();
                legal(
                    self.model.private() && !model.reflects(*slot) && model.opens(*slot, &items),
                )?;
                let values = self.model.values(*source, parents)?;
                self.data
                    .bind_items((*id)?, *slot, *source, &parents.clone().into());
                let d = self.model.domain(*list)?;
                let values = values.into_iter().map(Base::Value);
                self.model.domains[d].model.set(*slot, values.collect())
            }
            Op::Clear(rows) => {
                self.data.clear(*rows);
                self.model = Model::new(slots, *rows)
            }
            Op::Read(_) => {}
        }
        Some(())
    }
    fn each(&mut self, each: &Each, ops: &[Op]) -> Option<()> {
        let &Each {
            list,
            item,
            result,
            target,
            ..
        } = each;
        let (n, slots) = (self.model.rows, self.model.slots);
        let rows: Vec<_> = each.rows.iter().copied().filter(|&r| r < n).collect();
        let whole: Vec<_> = (0..n).collect();
        let values = self.model.values(list, &rows)?;
        self.model.opens(target, &rows).then_some(())?;
        let full = rows.len() == n;
        let lent = self
            .data
            .list(list)
            .filter(|v| full && v.2 == item)
            .is_some();
        let domain = self.model.domain(list).filter(|_| lent);
        let items = |v: Lists| matches!(v.items(), Lent::Stored(_, slot) if slot == item);
        let computed = !lent && self.data.lists(list).is_some_and(items);
        let picks = self.model.picks(list, &rows).filter(|_| computed);
        (picks.is_some() || !computed).then_some(())?;
        let (offsets, items) = V::spread(&values);
        let (mut data, mut model) = (self.spare(), Model::new(slots, items.len()));
        if let Some(d) = domain {
            self.data.exchange_list(list, &mut data);
            std::mem::swap(&mut model, &mut self.model.domains[d].model)
        } else {
            let spread = self.data.spread(list, &rows, false);
            let bare = values.iter().filter(|v| v.kind() != Kinds::LIST).count();
            assert_eq!(
                (&spread.offsets, spread.absent.len()),
                (&offsets, bare),
                "spread {list:?}"
            );
            data.clear(items.len());
            data.adopt(item, &self.data, list, spread);
            let from = picks.map(|(d, picks)| (&self.model.domains[d].model, picks));
            match from.filter(|(from, _)| from.shared.is_none()) {
                Some((from, picks)) => model = from.select(&picks),
                None => model.set(item, items.into_iter().map(Base::Value).collect()),
            }
        }
        self.enter(&mut data, &mut model, lent || self.model.locked, ops);
        let all: Vec<_> = (0..model.rows).collect();
        let present = |v: &Vec<V>| v.iter().all(|v| !matches!(v, V::Missing));
        let results = model.values(result, &all).filter(present);
        let copies = results.as_ref().map(|_| {
            let copies = all.iter().map(|&i| Variable::from(data.at(result, i)));
            copies.collect::<Vec<_>>()
        });
        model.pinned.extend(results.is_some().then_some(result));
        if let Some(d) = domain {
            self.data.exchange_list(list, &mut data);
            self.model.domains[d].model = model
        } else {
            let (parents, id) = (vec![], None);
            self.model.domains.push(Domain { model, parents, id })
        }
        let place = domain.unwrap_or(self.model.domains.len() - 1);
        let spans: Vec<_> = offsets.windows(2).map(|o| o[0]..o[1]).collect();
        let whole = (full || self.data.vacant(target)) && self.model.opens(target, &whole);
        if results.is_some() && whole && !self.model.reflects(target) {
            match domain {
                Some(_) => self.data.project_list(target, list, result),
                None => (self.data).publish_items(target, &rows, offsets, &mut data, result),
            }
            let row = |r: usize| match rows.iter().position(|&q| q == r) {
                Some(k) => Base::List(place, result, spans[k].clone()),
                None => Base::Value(V::Missing),
            };
            self.model.set(target, (0..n).map(row).collect())
        } else if let Some((results, copies)) = results.zip(copies) {
            let mut out = self.data.buffer();
            let list = |s: &Range<usize>| Variable::from_array(copies[s.clone()].to_vec());
            out.values().extend(spans.iter().map(|s| list(s).into()));
            self.data.commit(target, &rows, out);
            let lists = spans.iter().map(|s| V::List(results[s.clone()].to_vec()));
            self.model.write(target, &rows, lists.collect())
        }
        self.spare.push(data);
        Some(())
    }
    fn member(&mut self, source: Slot, item: Slot, mut values: Vec<V>) -> Option<()> {
        let (n, slots) = (self.model.rows, self.model.slots);
        let mut data = self.spare();
        let spread = self.data.spread(source, &(0..n).collect::<Vec<_>>(), true);
        let (offsets, mut absent) = (spread.offsets.clone(), spread.absent.clone());
        let (expected, mut items) = V::spread(&values);
        assert_eq!(offsets, expected, "spread {source:?}");
        let mut parents = Column::parents(&offsets, 0..n);
        let singles = absent.iter_mut().filter(|(_, v)| v.is_record());
        let mut singles: Vec<_> = singles.collect();
        for (r, _) in &singles {
            items.push(values[*r].clone());
            parents.push(*r)
        }
        (!items.is_empty()).then_some(())?;
        data.clear(items.len());
        data.adopt(item, &self.data, source, spread);
        data.share(item);
        let mut model = Model::new(slots, items.len());
        model.set(item, items.into_iter().map(Base::Value).collect());
        model.share(item);
        model.pinned.push(item);
        for (i, (r, v)) in (offsets[n]..).zip(&mut singles) {
            *v = data.at(item, i);
            values[*r] = model.value(item, i).unwrap()
        }
        let id = (self.data).publish_list(source, offsets.clone(), &mut data, item);
        self.data.list_exceptions(source, absent);
        let place = self.model.domains.len();
        let row = |r: usize| match values[r].kind() {
            Kinds::LIST => Base::List(place, item, offsets[r]..offsets[r + 1]),
            _ => Base::Value(values[r].clone()),
        };
        let id = Some(id);
        self.model.domains.push(Domain { model, parents, id });
        self.model.set(source, (0..n).map(row).collect());
        self.spare.push(data);
        Some(())
    }
}

fn same(route: &str, slot: Slot, row: usize, got: V, want: &V) {
    let (got, want) = (got.text(), want.text());
    assert!(
        got == want,
        "{route} of {slot:?} row {row}: {got} instead of {want}"
    )
}

/// Read every slot and row through every route.
fn inspect<'s>(data: &'s Storage<'s>, model: &Model, random: &mut Random, all: bool, held: &Held) {
    let rows: Vec<_> = (0..model.rows).filter(|_| random.one(2)).collect();
    let scanned = &rows;
    let slots: Vec<_> = model.slots.iter().map(|(s, _)| s).collect();
    let from = random.below(slots.len());
    let scan = Scan::new(scanned);
    for k in 0..slots.len() {
        let s = slots[(from + k) % slots.len()];
        if !all && !random.one(3) {
            continue;
        }
        let values: Vec<Known> = (0..model.rows).map(|r| model.value(s, r)).collect();
        for (r, v) in values.iter().enumerate() {
            let Ok(v) = v else {
                if let Err(false) = v {
                    (data.at(s, r), data.observe(s, r));
                }
                continue;
            };
            cell(data, model, random, all, (s, r), v);
            if !matches!(v, V::Missing) && random.one(8) && held.borrow().len() < 40 {
                held.borrow_mut()
                    .push((data.at(s, r).materialize(), v.clone()))
            }
            let (t, q) = (*random.pick(&slots), random.below(model.rows));
            if let Ok(w) = model.value(t, q) {
                let (a, b) = (data.observe(s, r), data.observe(t, q));
                let equal = v.text() == w.text() || v.absent() && w.absent();
                assert_eq!(a.equals(&b), equal, "{s:?}/{r} equals {t:?}/{q}");
                assert!(!a.same_source(&b) || equal, "{s:?}/{r} is no {t:?}/{q}")
            }
        }
        let rows: Vec<_> = (0..model.rows)
            .filter(|&r| values[r].is_ok() && !random.one(4))
            .collect();
        subset(data, model, s, &rows, &values);
        if scanned.iter().all(|&r| !matches!(values[r], Err(true))) {
            if let Some(Lent::Stored(items, item)) = data.lists(s).map(|v| v.items())
                && let Some(d) = model.domain(s)
                && random.one(2)
            {
                let child = &model.domains[d].model;
                let known = |&r: &usize| r < child.rows && child.value(item, r).is_ok();
                for t in child
                    .slots
                    .descendants(item)
                    .filter(|_| scanned.iter().all(known))
                {
                    let column = scan.view(items.view(t));
                    for &r in scanned {
                        same(
                            "shared scan of items",
                            t,
                            r,
                            V::from(&column.at(r)),
                            &child.value(t, r).unwrap(),
                        )
                    }
                }
            }
            let column = scan.view(data.view(s));
            for &r in scanned.iter().filter(|&&r| values[r].is_ok()) {
                same(
                    "shared scan",
                    s,
                    r,
                    V::from(&column.at(r)),
                    values[r].as_ref().unwrap(),
                )
            }
        }
        if let Some(Lent::Stored(items, item)) = data.lists(s).map(|v| v.items()) {
            if let Some(d) = model.domain(s) {
                assert_eq!(items.len(), model.domains[d].model.rows);
                assert!(matches!(
                    items.layout()[item].step,
                    Step::Scope | Step::Field(_) | Step::Index(_)
                ));
                inspect(items, &model.domains[d].model, random, all, held)
            }
        }
        if !values.iter().any(|v| matches!(v, Err(true))) {
            let column = data.view(s);
            series(&Series::new(column, None, false), s, &values, [false; 2], 0);
            let clean = |v: &Known| v.clone().map(|v| v.merged());
            let values: Vec<_> = values.iter().map(clean).collect();
            series(
                &Series::new(column, Some(&["b"]), true),
                s,
                &values,
                [true; 2],
                0,
            )
        }
    }
}

fn cell<'s>(
    data: &'s Storage<'s>,
    model: &Model,
    random: &mut Random,
    all: bool,
    (s, r): (Slot, usize),
    v: &V,
) {
    let omit: Option<&[&str]> = Some(&["b"]);
    let null = match v {
        V::Missing => V::Null,
        v => v.clone(),
    };
    let from = random.below(14);
    for k in 0..14 {
        if !all && !random.one(3) {
            continue;
        }
        let check = |route: &str, got: ValueRef, want: &V| same(route, s, r, V::from(&got), want);
        match (from + k) % 14 {
            0 => check("at", data.at(s, r), v),
            1 => check("observe", data.observe(s, r), v),
            2 => check("view", data.view(s).at(r), v),
            3 => check(
                "observe.materialize",
                data.observe(s, r).materialize().into(),
                &null,
            ),
            4 => {
                let reader = data.reader(s);
                check("reader", reader.at(r), v);
                check("reader.observe", reader.observe(r), v);
                (reader.view().into_iter()).for_each(|c| check("reader.view", c.at(r), v));
                (data.input(s).into_iter()).for_each(|c| check("column", c.at(r), v));
                data.input_view(s)
                    .into_iter()
                    .for_each(|c| check("input", c.at(r), v));
                if let Some((entries, i)) = reader.entries().zip(reader.entry(r)) {
                    check("entry", entries.at(i), v)
                }
                if let Some(lists) = reader.lists() {
                    let items = lists.items().view();
                    match lists.range(r) {
                        Some(range) => {
                            let items = range.map(|i| V::from(&items.at(i)));
                            same("lists", s, r, V::List(items.collect()), v)
                        }
                        None => {
                            let own = lists.missing().any(|row| row == r);
                            let own = own || reader.view().is_some_and(|v| v.whole().is_none());
                            assert!(own || v.kind() != Kinds::LIST, "list of {s:?} row {r}")
                        }
                    }
                    if let Some(offsets) = lists.whole(data.len()) {
                        let len = lists.range(r).map_or(0, |range| range.len());
                        assert_eq!(offsets[r + 1] - offsets[r], len, "offsets of {s:?} row {r}")
                    }
                }
            }
            5 => {
                let step = &model.slots[s].step;
                if !matches!(step, Step::Scope) {
                    let reader = data.project_reader(model.slots[s].parent, step);
                    check("project_reader", reader.observe(r), v);
                    check("project_reader.at", reader.at(r), v)
                }
            }
            6 => {
                let cell = data.observe(s, r);
                assert_eq!(cell.kind(), v.kind(), "kind of {s:?} row {r}");
                for key in ["a", "b", "c", "d"] {
                    let step = Step::Field(key.into());
                    let want = v.project(&step);
                    check("field", cell.field(key), &want);
                    check("at.field", data.at(s, r).field(key), &want);
                    check(
                        "project_reader.field",
                        data.project_reader(s, &step).observe(r),
                        &want,
                    );
                    let mut seen = false;
                    cell.any_field(|k, v| {
                        seen |= k == key && v.kind() != Kinds::MISSING;
                        false
                    });
                    assert_eq!(
                        seen,
                        want.kind() != Kinds::MISSING,
                        "any_field {key} of {s:?} row {r}"
                    )
                }
            }
            7 => {
                for i in 0..3 {
                    let want = v.project(&Step::Index(i));
                    if v.kind() == Kinds::LIST {
                        check("element", data.observe(s, r).element(i), &want);
                        data.element(s, r, i)
                            .into_iter()
                            .for_each(|c| check("items", c, &want))
                    }
                }
            }
            8 => check("omit", data.read(s, r, omit), &v.without("b")),
            9 => {
                let copy = data.detached(s, r);
                check("detached", copy.shallow_clone().into(), &null);
                if copy.is_object() {
                    copy.dot_insert("zz", Variable::Null);
                }
            }
            10 | 11 => {
                let omit = omit.filter(|_| random.one(2));
                let copy = data.merged(s, r, omit);
                let want = v.merged();
                let want = if omit.is_some() {
                    want.without("b")
                } else {
                    want
                };
                check("merged", copy.shallow_clone().into(), &want);
                if copy.is_object() {
                    copy.dot_insert("zz", Variable::Null);
                }
            }
            12 => {
                let rows = [r];
                let scan = Scan::new(&rows);
                check("scan", scan.view(data.view(s)).at(r), v)
            }
            _ => {
                let order = |v: Variable| V::from(&v).ordered();
                let (a, b) = (data.at(s, r).materialize(), data.observe(s, r));
                let b = V::from(&b).ordered();
                assert!(
                    matches!(v, V::Missing) || v.shared() || order(a.clone()) == b,
                    "order of {s:?} row {r}: {} {b}",
                    order(a)
                )
            }
        }
    }
}

/// What the storage decides for several rows at once.
fn subset(data: &Storage, model: &Model, s: Slot, rows: &[usize], values: &[Known]) {
    let value = |r: usize| values[r].as_ref().unwrap();
    let kinds: Kinds = rows.iter().map(|&r| value(r).kind()).collect();
    if rows.is_empty() {
        return;
    }
    let reader = data.reader(s);
    assert_eq!(reader.kinds(rows), kinds, "kinds of {s:?} rows {rows:?}");
    assert_eq!(
        data.absent(s, rows),
        kinds.has(Kinds::ABSENT),
        "absent {s:?} rows {rows:?}"
    );
    let other = [Kinds::NULL, Kinds::FIELDLESS].into_iter().collect();
    assert!(
        kinds != Kinds::RECORD || reader.records(rows),
        "records of {s:?} rows {rows:?}"
    );
    assert!(
        !kinds.has(other) || !reader.records(rows),
        "no records in {s:?} rows {rows:?}: {kinds:?}"
    );
    assert!(data.dynamic(s, rows).is_empty());
    assert_eq!(data.vacant(s), model.vacant(s), "vacant {s:?}");
    let scan = Scan::new(rows);
    let column = scan.view(data.view(s));
    rows.iter()
        .for_each(|&r| same("scan of rows", s, r, V::from(&column.at(r)), value(r)));
    for &r in data.flat(s, rows, None).iter() {
        let plain = value(r).kind() == Kinds::RECORD && value(r).merged().text() == value(r).text();
        assert!(plain, "flat {s:?} row {r}")
    }
    for (a, _) in model.slots.iter() {
        let known = |r: &usize| model.value(a, *r).is_ok();
        let rows: Vec<_> = rows.iter().copied().filter(known).collect();
        for &r in data.flat(s, &rows, Some(a)).iter() {
            let (prior, v) = (model.value(a, r).unwrap(), value(r));
            let merged = match v.kind().has(Kinds::NESTED) {
                true => prior.merge(v.clone(), true),
                false => prior,
            };
            assert_eq!(merged.text(), v.text(), "flat {s:?} over {a:?} row {r}")
        }
    }
}

fn series(series: &Series, s: Slot, values: &[Known], [omit, merged]: [bool; 2], depth: usize) {
    let known = || {
        values
            .iter()
            .enumerate()
            .filter_map(|(r, v)| Some((r, v.as_ref().ok()?)))
    };
    for (r, v) in known() {
        if !merged {
            same("series", s, r, V::from(&series.at(r)), v)
        }
        let want = if omit { v.without("b") } else { v.clone() };
        same(
            "series value",
            s,
            r,
            V::from(&series.value(r)),
            &V::from(&want.variable()),
        )
    }
    if depth == 2 {
        return;
    }
    let mut fields = series.fields();
    for key in ["a", "b", "c", "d"] {
        let field: Vec<_> = values
            .iter()
            .map(|v| v.clone().map(|v| v.field(key)))
            .collect();
        let found = fields.iter().position(|(k, _)| k.as_str() == key);
        let found = found.map(|i| fields.remove(i).1);
        let present = || {
            field
                .iter()
                .any(|v| v.as_ref().is_ok_and(|v| v.kind() != Kinds::MISSING))
        };
        for part in [found, series.field(key)] {
            match part {
                Some(part) => fields_of(&part, s, values, &field, omit, depth),
                None => assert!(
                    !present() || omit && key == "b",
                    "series field {key} of {s:?}"
                ),
            }
        }
    }
    let (offsets, items) = series.items();
    for (r, v) in known().filter(|(_, v)| v.kind() == Kinds::LIST) {
        let list = (offsets[r]..offsets[r + 1]).map(|i| V::from(&items.at(i)));
        same("series items", s, r, V::List(list.collect()), v)
    }
}
/// Rows where the level above holds no record do not count.
fn fields_of(part: &Series, s: Slot, above: &[Known], values: &[Known], omit: bool, depth: usize) {
    let counts = |v: &Known| v.as_ref().is_ok_and(|v| v.kind() == Kinds::RECORD);
    let values = above.iter().zip(values);
    let values: Vec<_> = values
        .map(|(a, v)| if counts(a) { v.clone() } else { Err(false) })
        .collect();
    series(part, s, &values, [omit, false], depth + 1)
}

fn layout(random: &mut Random) -> Slots {
    let mut slots = Slots::new();
    for k in 0..4 {
        let scope = if k == 0 { Slot::ROOT } else { slots.scope() };
        for _ in 0..1 + random.below(5) {
            let mut slot = scope;
            for _ in 0..1 + random.below(3) {
                slot = slots.field(slot, KEYS[random.below(3)])
            }
            if random.one(6) {
                slots.element(slot, random.below(2));
            }
        }
    }
    let all: Vec<_> = slots.iter().map(|(s, _)| s).collect();
    all.into_iter().for_each(|s| slots.collection(s, KEYS));
    slots
}

thread_local! { static PLACE: RefCell<String> = RefCell::default() }
fn attempt(seed: u64, ops: &[Op]) -> Result<(), String> {
    let run = || {
        let mut random = Random::new(seed);
        let slots = layout(&mut random);
        let rows = 1 + random.below(4);
        let inputs = Inputs::default();
        let mut state = State {
            inputs: &inputs,
            data: Storage::new(&slots, rows),
            model: Model::new(&slots, rows),
            spare: vec![],
            eager: seed % 2 == 0,
            held: Held::default(),
        };
        state.run(ops);
        inspect(&state.data, &state.model, &mut random, true, &state.held);
        for (v, text) in inputs.given.borrow().iter() {
            assert_eq!(V::from(v).text(), *text, "a value of the caller")
        }
    };
    catch_unwind(AssertUnwindSafe(run)).map_err(|e| {
        let text = e.downcast_ref::<String>().cloned();
        let text = text.unwrap_or_else(|| e.downcast_ref::<&str>().unwrap_or(&"panic").to_string());
        format!("{text} at {}", PLACE.with_borrow(String::clone))
    })
}

fn case(seed: u64) -> Result<(), String> {
    let mut random = Random::new(seed);
    let slots = layout(&mut random);
    let mut ops = Op::several(&mut random, &slots, &mut vec![], 0, 14);
    let mut error = match attempt(seed, &ops) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    while let Some((fewer, e)) = (Op::shorter(&ops).into_iter())
        .find_map(|ops| Some((ops.clone(), attempt(seed, &ops).err()?)))
    {
        (ops, error) = (fewer, e)
    }
    let name = |s: Slot| {
        let path = slots.ancestors(s).filter(|&s| s != Slot::ROOT);
        format!(
            "{s:?} {:?} in {:?}",
            slots[s].step,
            path.map(Slot::index).collect::<Vec<_>>()
        )
    };
    let ops: Vec<_> = ops.iter().map(|op| format!("{op:?}")).collect();
    let used = |s: &Slot| {
        ops.iter()
            .chain([&error])
            .any(|op| op.contains(&format!("{s:?}")))
    };
    let names: Vec<_> = slots
        .iter()
        .map(|(s, _)| s)
        .filter(used)
        .map(name)
        .collect();
    Err(format!(
        "seed {seed}: {error}\n{}\n{}",
        names.join("\n"),
        ops.join("\n")
    ))
}

#[test]
fn a_storage_reads_like_plain_copies() {
    let set = |name: &str| std::env::var(name).ok()?.parse::<u64>().ok();
    let (from, count) = (
        set("STORAGE_SEED").unwrap_or(1),
        set("STORAGE_SEEDS").unwrap_or(400),
    );
    std::panic::set_hook(Box::new(|info| {
        PLACE.set(
            info.location()
                .map(|l| format!("{}:{}", l.file(), l.line()))
                .unwrap_or_default(),
        )
    }));
    let half = |k: u64| {
        (from + k..from + count)
            .step_by(2)
            .filter_map(|seed| case(seed).err())
            .collect::<Vec<_>>()
    };
    let mut failed = std::thread::scope(|s| {
        let halves = [0, 1].map(|k| s.spawn(move || half(k)));
        halves.map(|half| half.join().unwrap()).concat()
    });
    let _ = std::panic::take_hook();
    failed.sort_by_key(String::len);
    assert!(
        failed.is_empty(),
        "{} failures\n\n{}",
        failed.len(),
        failed.join("\n\n")
    )
}
