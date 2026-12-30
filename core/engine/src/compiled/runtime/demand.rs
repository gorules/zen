use super::{
    Block, Cell, Column, Context, EntityList, EvaluationError, Executions, Frame, Kinds, Member,
    Op, Paths, Picks, Policy, PolicyError, Range, Read, Required, Site, Slot, Slots, Variable,
};
use crate::compiled::intake::Intake;
use crate::compiled::plan::{Choice, Demand, Part};
use crate::compiled::wire::Json;
use crate::policy::refs::Pools;
use std::borrow::Cow;
use std::collections::BTreeMap;
use zen_expression::lane::rows::{BySlot, Observe};
use zen_types::symbol::Symbol;

impl<'a> Frame<'a> {
    pub(super) fn admit(&mut self, p: &Policy, cx: &mut Context) {
        let schema = &p.schema.input_schema;
        let n = self.data.len();
        let zone = cx.evaluation.timezone;
        let mut pools = vec![];
        if !p.pools.is_empty() {
            pools.extend((0..n).map(|r| Pools::new(&self.data.at(Slot::ROOT, r), &p.pools)))
        }
        let mut intake = Intake {
            schema,
            layout: self.data.layout(),
            lists: &p.lists,
            pools: &pools,
            zone,
            passed: vec![false; n],
            dates: vec![],
        };
        if let Some(Column::Struct(columns)) = self.data.input(Slot::ROOT) {
            intake.passed.fill(true);
            intake.check(columns)
        }
        let Intake { passed, dates, .. } = intake;
        let mut converted = vec![];
        for r in (0..n).filter(|&r| !passed[r]) {
            let raw = self.data.at(Slot::ROOT, r);
            if schema.accepts(&raw, pools.get(r)) {
                continue;
            }
            cx.observe(|d| d.records += 1);
            let input = raw.materialize();
            let date = schema.convert_dates(&input, zone);
            let valid = |v: &Variable| schema.accepts(&v.clone().into(), pools.get(r));
            if !date.as_ref().is_some_and(valid) {
                let errors = schema.validate(date.as_ref().unwrap_or(&input));
                if !errors.is_empty() {
                    let error = PolicyError::InputValidationFailed { errors };
                    self.fail(r, EvaluationError::Policy(error));
                    continue;
                }
            }
            converted.extend(date.map(|v| (r, v)))
        }
        if converted.is_empty() {
            for d in dates {
                let mut out = self.data.buffer();
                *out.values() = d.values;
                match d.list {
                    None => self.publish(d.slot, out),
                    Some(list) => {
                        let k = self.expand(p, list, cx);
                        let id = self.members[k].id;
                        self.data.items(id).set(d.slot, out)
                    }
                }
            }
        } else {
            for r in (0..n).filter(|&r| passed[r] && !dates.is_empty()) {
                let input = self.data.at(Slot::ROOT, r).materialize();
                converted.extend(schema.convert_dates(&input, zone).map(|v| (r, v)))
            }
            let mut out = self.data.buffer();
            out.values()
                .extend((0..n).map(|r| self.data.at(Slot::ROOT, r)));
            for (r, v) in converted {
                out.replace(r, v.into())
            }
            self.publish(Slot::ROOT, out)
        }
        let pooled = |t: &EntityList| p.references.iter().any(|f| f.pool == t.source);
        for &i in p.written.iter().filter(|&&i| pooled(&p.lists[i])) {
            self.expand(p, i, cx);
        }
        for field in &p.references {
            let mut out = self.data.buffer();
            out.values().extend((0..n).map(|r| {
                let resolve = |v: Cell<'a>| {
                    let found = v.text().and_then(|id| pools[r].find(&field.target, id));
                    found.map_or(v, |i| {
                        (self.data.element(field.pool, r, i))
                            .unwrap_or_else(|| self.data.at(field.pool, r).element(i))
                    })
                };
                let v = self.data.at(field.slot, r);
                match v.list_len().filter(|_| field.array) {
                    Some(len) => Variable::from_array(
                        (0..len)
                            .map(|i| resolve(v.element(i)).materialize())
                            .collect(),
                    )
                    .into(),
                    None if field.array => v,
                    None => resolve(v),
                }
            }));
            self.publish(field.slot, out)
        }
        self.require(p);
        for &i in p.written.iter().filter(|&&i| !pooled(&p.lists[i])) {
            self.expand(p, i, cx);
        }
    }
    fn require(&mut self, p: &Policy) {
        let rows: Vec<_> = (0..self.data.len()).collect();
        let mut gaps = vec![];
        for (record, fields) in &p.asked {
            if self.data.reader(*record).kinds(&rows).has(Kinds::RECORD) {
                gaps.extend(fields.iter().filter(|&&s| self.data.absent(s, &rows)))
            }
        }
        let open = |steps: &[Slot]| steps.iter().any(|s| gaps.contains(s));
        let open = |req: &&Required| open(&req.steps) && open(&req.fallback);
        let open: Vec<_> = p.required.iter().filter(open).collect();
        if open.is_empty() {
            return;
        }
        for r in 0..self.data.len() {
            let missing = |steps: &[Slot]| {
                for &slot in steps {
                    let parent = self.data.layout()[slot].parent;
                    if !self.data.observe(parent, r).is_record() {
                        return false;
                    }
                    if self.data.observe(slot, r).is_null() {
                        return true;
                    }
                }
                false
            };
            let missing: Vec<_> = open
                .iter()
                .filter(|req| missing(&req.steps) && missing(&req.fallback))
                .map(|req| req.path.clone())
                .collect();
            if !missing.is_empty() {
                self.fail(
                    r,
                    EvaluationError::Policy(PolicyError::MissingRequiredInputs {
                        goals: p.goals.clone(),
                        missing,
                    }),
                )
            }
        }
    }
    pub(super) fn policy(&mut self, p: &Policy, rows: &[usize], cx: &mut Context) {
        let mut paths = Paths::new(p, rows);
        let mut chosen = BTreeMap::new();
        while let Some((index, part)) = paths.next(usize::MAX, self.data.len()) {
            let b = &p.blocks[index];
            let picks = match part {
                Part::Whole => &mut Picks::default(),
                _ => chosen.entry(index).or_default(),
            };
            let live = self.lively(paths.rows());
            if !live.is_empty() {
                self.block(p, b, part, &live, picks, cx)
            }
            drop(live);
            match part {
                Part::Choose => {
                    paths.part(|at, r| self.live(r).then(|| self.asked(b, picks, at, r)))
                }
                _ => paths.pass(),
            }
        }
    }
    /// The blocks which must run for a row before the block can finish.
    fn asked(&self, b: &Block, picks: &Picks, at: &Demand, row: usize) -> Choice {
        let Op::Switch(s) = &b.op else { unreachable!() };
        let mut items = row..row + 1;
        if let Some(m) = &b.member {
            let mut members = self.members.iter();
            let state = members.find(|state| state.list == m.list);
            items = state.expect("an open list").spans[row].0.clone()
        }
        let mut reads: Vec<_> = items.flat_map(|i| s.needs(picks.hits(i))).collect();
        if b.member.is_some() {
            reads.sort_by_key(|read| &read.path)
        }
        let mut asked = Choice::new();
        for id in reads.into_iter().flat_map(Read::blocks) {
            if at.pending(id) && !asked.contains(&id) {
                asked.push(id)
            }
        }
        asked
    }
    /// Choose for some rows, write the results, or both.
    fn block(
        &mut self,
        p: &Policy,
        b: &Block,
        part: Part,
        rows: &[usize],
        picks: &mut Picks,
        cx: &mut Context,
    ) {
        let caller = cx.journal.as_deref_mut().and_then(|journal| {
            let rows = rows.iter().copied().filter(|_| part != Part::Finish);
            journal.enter(Some(&b.owner.policy_path), &b.owner.block_id, rows)
        });
        self.fill(p, b, part, rows, picks, cx);
        self.report(rows, cx);
        if let Some(journal) = cx.journal.as_deref_mut() {
            journal.leave(caller, std::iter::empty())
        }
    }
    /// A block of a list works on its items as rows.
    fn fill(
        &mut self,
        p: &Policy,
        b: &Block,
        part: Part,
        rows: &[usize],
        picks: &mut Picks,
        cx: &mut Context,
    ) {
        let list = b.member.as_ref().map(|m| self.expand(p, m.list, cx));
        let items = self.items(list, rows);
        if items.is_empty() {
            return;
        }
        let references = self.data.layout().references;
        let mut roots = vec![];
        if let (Some(k), Some(m)) = (list, &b.member) {
            match references {
                true => {
                    let root = |&r: &usize| self.data.observe(Slot::ROOT, r).materialize();
                    roots.extend(self.members[k].parents.iter().map(root))
                }
                false => self.bind(k, &p.lists[m.list], b, m, cx),
            }
        }
        let entity = b.member.as_ref().map(|m| &p.lists[m.list]);
        let enter = |frame: &mut Self, items: &[usize]| {
            let list = entity.filter(|_| references)?;
            Some(frame.enter(list, items[0], &roots[items[0]]))
        };
        let site = Site::Policy(b);
        // Items share the draws of their row, so each one finishes in turn.
        let single = list.is_some() && (references || b.effects > 0 && b.op.in_turn());
        let step = |items: &[usize]| if single { 1 } else { items.len().max(1) };
        if let (Op::Switch(s), Part::Whole | Part::Choose) = (&b.op, part) {
            self.lend(list, rows, |frame, _| {
                for items in items.chunks(step(&items)) {
                    enter(frame, items);
                    frame.select(s, items, site, picks, cx)
                }
            })
        }
        if part == Part::Choose {
            return;
        }
        let live = self.lively(Cow::Borrowed(rows));
        let items = match live.len() < rows.len() {
            true => self.items(list, &live),
            false => items,
        };
        let rows = &*live;
        let mut traces = std::mem::take(&mut self.traces);
        self.lend(list, rows, |frame, spans| {
            for items in items.chunks(step(&items)) {
                let lent = enter(frame, items).flatten();
                match &b.op {
                    Op::Assign(a) => frame.assign(a, items, site, cx),
                    Op::Assert(t, c) => frame.assertion(b, t, c, items, picks, cx),
                    Op::Switch(s) => frame.commit(s, items, site, picks, cx),
                    _ => unreachable!(),
                }
                if let Some(lent) = lent {
                    lent.give_back()
                }
            }
            if cx.options.trace {
                let notes = frame.notes.take();
                let mut executions = Executions::new(p, b, &frame.data, picks, notes);
                for &r in rows {
                    let (span, single) = spans.get(r).cloned().unwrap_or((r..r + 1, true));
                    let items: Vec<_> = span.take_while(|&i| frame.live(i)).collect();
                    let mut path = b.member.as_ref().map(|m| Json::path(&p.lists[m.list].path));
                    if let Some(path) = path.as_mut().filter(|_| !single && items.len() == 1) {
                        path.push_str("/0")
                    }
                    if !items.is_empty() {
                        executions.write(&mut traces[r], &items, path.as_deref())
                    }
                }
            }
            frame.withhold(&b.writes, &items)
        });
        self.traces = traces;
        if let (Some(k), Some(m)) = (list, &b.member) {
            self.lift(k, &p.lists[m.list], m, rows);
            let source = p.lists[m.list].source;
            self.changed(if references { Slot::ROOT } else { source })
        }
    }
    fn items<'r>(&self, list: Option<usize>, rows: &'r [usize]) -> Cow<'r, [usize]> {
        let Some(k) = list else { return rows.into() };
        let spans = rows.iter().map(|&r| self.members[k].spans[r].0.clone());
        let mut items: Vec<_> = spans.flatten().collect();
        items.sort_unstable();
        items.into()
    }
    /// Nothing is stored below a null or any other value without fields.
    fn withhold(&mut self, writes: &[Slot], rows: &[usize]) {
        if self.data.layout().references {
            return;
        }
        let without = Kinds::from_iter([Kinds::NULL, Kinds::FIELDLESS]);
        for &slot in writes {
            for parent in self.data.layout().ancestors(slot) {
                let parent = self.data.reader(parent);
                if parent.kinds(rows).has(without) {
                    let bare = |r: &usize| parent.observe(*r).kind().has(without);
                    let bare: Vec<_> = rows.iter().copied().filter(bare).collect();
                    drop(parent);
                    self.write(slot, &bare, |_, _| Cell::Missing)
                }
            }
        }
    }
    /// Give the parents what their items wrote to them. The last item wins.
    fn lift(&mut self, k: usize, list: &EntityList, m: &Member, rows: &[usize]) {
        for &(view, item, parent) in &m.lifts {
            let state = &self.members[k];
            let mut out = self.data.buffer();
            let items = self.data.items(state.id);
            let (mut own, mut last, mut written) = (vec![], vec![], vec![]);
            for &r in rows {
                let span = state.spans[r].0.clone();
                let (kept, mut lent): (Vec<_>, Vec<_>) =
                    span.partition(|&i| list.keeps(&items.observe(list.item, i)));
                own.extend(kept);
                if let Some(i) = lent.pop() {
                    last.push(i);
                    written.push(r)
                }
            }
            own.sort_unstable();
            items.copy(item, view, &own);
            out.gather(&items.reader(view), &last);
            self.scatter(parent, &written, out);
            self.withhold(&[parent], &written)
        }
    }
    /// Run on the rows, or on the items of a list which it gets for the time,
    /// and then give their errors to the rows.
    fn lend(
        &mut self,
        list: Option<usize>,
        rows: &[usize],
        run: impl FnOnce(&mut Self, &[(Range<usize>, bool)]),
    ) {
        let Some(k) = list else { return run(self, &[]) };
        let mut members = std::mem::take(&mut self.members);
        let state = &mut members[k];
        self.data.lend(state.id, &mut state.frame.data);
        run(&mut state.frame, &state.spans);
        self.data.lend(state.id, &mut state.frame.data);
        let spans = rows.iter().map(|&r| (r, state.spans[r].0.clone()));
        self.raise(&mut state.frame, spans);
        self.members = members
    }
    fn expand(&mut self, p: &Policy, index: usize, cx: &mut Context) -> usize {
        if let Some(k) = self.members.iter().position(|m| m.list == index) {
            return k;
        }
        let list = &p.lists[index];
        let rows: Vec<_> = (0..self.data.len()).collect();
        let (mut frame, offsets, parents, absent) =
            self.open(list.source, list.item, &rows, true, cx);
        let mut spans: Vec<_> = offsets.windows(2).map(|w| (w[0]..w[1], false)).collect();
        let singles = absent.iter().filter(|(_, v)| v.is_record());
        let singles: Vec<_> = (offsets[rows.len()]..)
            .zip(singles)
            .map(|(i, (r, _))| (*r, list.item, i))
            .collect();
        for &(r, _, i) in &singles {
            spans[r] = (i..i + 1, true)
        }
        let id = (self.data).publish_list(list.source, offsets, &mut frame.data, list.item);
        if !self.data.layout().references {
            self.data.list_exceptions(list.source, absent);
            self.data.list_singles(list.source, singles)
        }
        self.members.push(Members {
            list: index,
            id,
            parents: parents.into(),
            spans,
            bound: vec![],
            frame,
        });
        self.members.len() - 1
    }
    /// Put an item under the name of its entity, next to the records of its
    /// parent. One which does not name its owner gets it for the time.
    fn enter(&mut self, list: &EntityList, i: usize, root: &Variable) -> Option<Lent> {
        let item = self.data.observe(list.item, i).materialize();
        let owner = list
            .owner
            .as_ref()
            .filter(|_| !list.keeps(&item.shallow_clone().into()));
        let owner = owner.and_then(|name| {
            let (path, _) = list.path.rsplit_once('.')?;
            Some((Symbol::from(&**name), root.dot(path)?))
        });
        let lent = owner.map(|(name, owner)| {
            let shown = item.depth_clone(1);
            let fields = shown.as_object().expect("a record");
            fields
                .borrow_mut()
                .insert(name.clone(), owner.shallow_clone());
            let item = item.shallow_clone();
            Lent {
                item,
                shown,
                name,
                owner,
            }
        });
        let shown = lent
            .as_ref()
            .map_or(item, |lent| lent.shown.shallow_clone());
        let root = root.depth_clone(1);
        if let Some(fields) = root.as_object() {
            let name = Symbol::from(&*list.entity_name);
            fields.borrow_mut().insert(name, shown);
        }
        self.write(Slot::ROOT, &[i], |_, _| root.shallow_clone().into());
        lent
    }
    fn bind(&mut self, k: usize, list: &EntityList, b: &Block, m: &Member, cx: &Context) {
        let layout = self.data.layout();
        let state = &mut self.members[k];
        let entity = |s: Slot| s == list.entity || layout.ancestors(s).any(|a| a == list.entity);
        let traced = (b.operands.iter())
            .map(|(_, slot)| slot)
            .filter(|&&s| cx.options.trace && !entity(s));
        for &slot in m.parents.iter().chain(traced) {
            if state.claim(layout, slot, slot, Slot::ROOT) {
                self.data.bind_items(state.id, slot, slot, &state.parents)
            }
        }
        let items = self.data.items(state.id);
        items.forward(list.entity, list.item);
        for &(view, item, parent) in &m.owners {
            if !state.claim(layout, view, parent, list.entity) {
                continue;
            }
            self.data.bind_items(state.id, view, parent, &state.parents);
            let items = self.data.items(state.id);
            let own: Vec<_> = (0..items.len())
                .filter(|&i| list.keeps(&items.observe(list.item, i)))
                .collect();
            items.copy(view, item, &own)
        }
    }
}

/// An item whose record is a copy while it shows its owner.
struct Lent {
    item: Variable,
    shown: Variable,
    name: Symbol,
    owner: Variable,
}
impl Lent {
    fn give_back(self) {
        let own = |(name, v): &(&Symbol, &Variable)| {
            **name != self.name || !Cell::from((*v).clone()).same_source(&self.owner.clone().into())
        };
        if let (Some(shown), Some(item)) = (self.shown.as_object(), self.item.as_object()) {
            let shown = shown.borrow();
            let fields = shown.iter().filter(own);
            (item.borrow_mut()).extend(fields.map(|(name, v)| (name.clone(), v.shallow_clone())))
        }
    }
}

impl EntityList {
    /// Does an item have a value of its own where others show their parent?
    fn keeps(&self, item: &Cell) -> bool {
        let owner = self.owner.as_ref().expect("owner");
        !item.is_record() || !matches!(item.field(owner), Cell::Missing)
    }
}

pub(super) struct Members<'a> {
    list: usize,
    id: usize,
    parents: std::rc::Rc<[usize]>,
    spans: Vec<(std::ops::Range<usize>, bool)>,
    bound: Vec<(Slot, Slot)>,
    pub(super) frame: Box<Frame<'a>>,
}
impl Members<'_> {
    pub(super) fn release(&mut self, layout: &Slots, write: Slot) {
        self.bound.retain(|&(_, s)| {
            s != write
                && !layout.ancestors(s).any(|a| a == write)
                && !layout.ancestors(write).any(|a| a == s)
        })
    }
    fn claim(&mut self, layout: &Slots, slot: Slot, source: Slot, root: Slot) -> bool {
        let within = |a: Slot, b: Slot| a == b || layout.ancestors(a).any(|s| s == b);
        if (self.bound.iter()).any(|&(b, _)| within(slot, b) && within(b, root)) {
            return false;
        }
        self.bound.retain(|&(b, _)| !within(b, slot));
        self.bound.push((slot, source));
        true
    }
}
