use super::*;
use std::cell::{Cell as Count, RefCell};

/// The input and loop items never change, so a name can stand for their slot.
#[derive(Clone, Copy, PartialEq)]
enum Place {
    Slot(Slot),
    /// A register and the number of loops around it.
    Reg(Reg, usize),
}

/// A value and the fields written over it. With such fields it is a record,
/// whatever it was before.
#[derive(Clone, PartialEq)]
pub(super) struct Name {
    value: Place,
    maybe: bool,
    fields: Vec<(Slot, Self)>,
}
impl Default for Name {
    fn default() -> Self {
        Self::new(Place::Slot(Slot::ROOT), false)
    }
}
impl Name {
    fn new(value: Place, maybe: bool) -> Self {
        let fields = Vec::new();
        Self {
            value,
            maybe,
            fields,
        }
    }
    fn field(&self, s: Slot) -> Option<&Self> {
        if s == Slot::ROOT {
            return Some(self);
        }
        self.fields.iter().find(|(k, _)| *k == s).map(|(_, v)| v)
    }
    fn set(&mut self, s: Slot, name: Self) {
        match self.fields.iter_mut().find(|(k, _)| *k == s) {
            _ if s == Slot::ROOT => *self = name,
            Some((_, v)) => *v = name,
            None => self.fields.push((s, name)),
        }
    }
    /// Can a row be without this value?
    fn optional(&self) -> bool {
        self.maybe && self.fields.is_empty()
    }
    pub(super) fn holds(&self, r: Reg) -> bool {
        matches!(self.value, Place::Reg(held, _) if held == r)
            || self.fields.iter().any(|(_, v)| v.holds(r))
    }
}

/// An assignment binds a name to a register. No value is ever changed.
impl<'a> Compiler<'a> {
    /// The names assigned in a node. The order of all names is part of a
    /// value when the program reads `$root`, so that then counts as one name.
    pub(super) fn written(&mut self, n: &'a Node<'a>) -> Vec<Slot> {
        let keys = RefCell::new(Vec::new());
        n.walk(|n| {
            if let Node::Assignments { list, .. } = n {
                keys.borrow_mut().extend(list.iter().map(|(key, _)| *key))
            }
        });
        let mut names = Vec::new();
        for key in keys.into_inner() {
            let Node::String(key) = key else { continue };
            let name = key.split('.').next().unwrap_or(key);
            let s = match self.whole {
                true => Slot::ROOT,
                false => self.slots.field(Slot::ROOT, name),
            };
            if !names.contains(&s) {
                names.push(s)
            }
        }
        names
    }
    pub(super) fn mentions(&self, s: Slot, n: &Node) -> isize {
        let count = Count::new(0);
        n.walk(|n| {
            count.set(match n {
                Node::Root => count.get() + 1,
                Node::Member {
                    node: Node::Root,
                    property: Node::String(_) | Node::Number(_),
                } => count.get() - 1,
                Node::Identifier(k) => {
                    let same = matches!(&self.slots[s].step, Step::Field(name) if name == k);
                    count.get() + isize::from(same)
                }
                _ => count.get(),
            })
        });
        count.get()
    }
    fn revisited(&self, s: Slot) -> bool {
        self.starts.iter().any(|(_, k, used)| *k == s && *used)
    }
    /// Does anything after this node read what it writes to a name?
    fn outlives(&self, s: Slot, n: &'a Node<'a>) -> bool {
        s == Slot::ROOT
            || self.revisited(s)
            || self.mentions(s, self.root.unwrap_or(n)) > self.mentions(s, n)
    }

    pub(super) fn put(&mut self, op: Op, code: &mut Vec<Instruction>) -> Reg {
        match op {
            Op::Project(r, steps) if steps.is_empty() => r,
            op => self.emit(op, code),
        }
    }
    /// A register that its consumer may empty.
    pub(super) fn own(&mut self, r: Reg, code: &mut Vec<Instruction>) -> Reg {
        if code.last().is_some_and(|i| i.dst == r) && !self.names.holds(r) {
            return r;
        }
        self.emit(Op::Project(r, Box::default()), code)
    }
    /// The register in the innermost loop. Each loop hands it to its items.
    fn bring(&mut self, mut r: Reg, depth: usize) -> Reg {
        if let Some(start) = self.starts.iter_mut().find(|(start, ..)| *start == r) {
            start.2 = true
        }
        for level in depth..self.lifts.len() {
            let known = self.lifts[level].iter().find(|(_, outer)| *outer == r);
            r = known.map(|(inner, _)| *inner).unwrap_or_else(|| {
                let inner = self.reserve();
                self.lifts[level].push((inner, r));
                inner
            })
        }
        r
    }
    fn below(&mut self, place: Place, path: &[Slot], mode: Lookup) -> Op {
        match place {
            Place::Slot(base) => {
                let s = (path.iter()).fold(base, |at, s| {
                    self.slots.add(at, self.slots[*s].step.clone())
                });
                self.reads.push(s);
                Op::Read(s, mode)
            }
            Place::Reg(r, depth) => {
                let steps = path.iter().map(|s| self.slots[*s].step.clone()).collect();
                Op::Project(self.bring(r, depth), steps)
            }
        }
    }
    fn steps_to(&self, s: Slot) -> Vec<Slot> {
        let mut path: Vec<_> = std::iter::once(s).chain(self.slots.ancestors(s)).collect();
        path.reverse();
        path
    }
    /// Read a slot as the assignments before this point left it.
    pub(super) fn read(&mut self, s: Slot, mode: Lookup, code: &mut Vec<Instruction>) -> Op {
        let path = self.steps_to(s);
        if mode == Lookup::Original || path[0] != Slot::ROOT {
            self.reads.push(s);
            return Op::Read(s, mode);
        }
        let (mut name, mut rest) = (&self.names, &path[1..]);
        while let Some(next) = rest.first().and_then(|s| name.field(*s)) {
            (name, rest) = (next, &rest[1..])
        }
        let name = name.clone();
        match rest.first() {
            None => self.record(&name, false, mode, code),
            Some(s) if !name.fields.is_empty() && matches!(self.slots[*s].step, Step::Index(_)) => {
                Op::Literal(Literal::Null)
            }
            _ => self.below(name.value, rest, mode),
        }
    }
    fn record(
        &mut self,
        name: &Name,
        fixed: bool,
        mode: Lookup,
        code: &mut Vec<Instruction>,
    ) -> Op {
        if name.fields.is_empty() {
            return self.below(name.value, &[], mode);
        }
        let base = self.below(name.value, &[], Lookup::Env);
        let base = (self.put(base, code), name.maybe);
        let mut fields = Vec::with_capacity(name.fields.len());
        for (s, field) in &name.fields {
            let value = self.record(field, fixed, Lookup::Env, code);
            let value = self.put(value, code);
            if let Step::Field(k) = &self.slots[*s].step {
                fields.push((k.clone(), value, field.optional()))
            }
        }
        Op::Overlay(Box::new(Overlay {
            base,
            fixed,
            fields,
        }))
    }
    fn write(&mut self, mut name: &mut Name, s: Slot, value: Place, code: &mut Vec<Instruction>) {
        let path = self.steps_to(s);
        for &s in &path[1..path.len() - 1] {
            if name.field(s).is_none() {
                let value = match name.value {
                    Place::Slot(base) => {
                        Place::Slot(self.slots.add(base, self.slots[s].step.clone()))
                    }
                    Place::Reg(..) => {
                        let op = self.below(name.value, &[s], Lookup::Env);
                        Place::Reg(self.emit(op, code), self.lifts.len())
                    }
                };
                name.set(s, Name::new(value, true))
            }
            let next = name.fields.iter_mut().find(|(k, _)| *k == s);
            name = &mut next.expect("opened field").1
        }
        name.set(s, Name::new(value, false))
    }
    pub(super) fn assignments(
        &mut self,
        list: &[(&'a Node<'a>, &'a Node<'a>)],
        output: Option<&'a Node<'a>>,
        code: &mut Vec<Instruction>,
    ) -> Result<Op, Error> {
        self.emit(Op::Writable, code);
        let mut result = output.is_none().then(|| {
            let empty = self.emit(Op::Object(Box::default()), code);
            Name::new(Place::Reg(empty, self.lifts.len()), false)
        });
        for (key, v) in list {
            let Node::String(key) = key else {
                return Err(Error::UnexpectedAssignedObject);
            };
            let r = self.node(v, code)?;
            let mut value = Place::Reg(r, self.lifts.len());
            if let Some(&Instruction {
                dst,
                step: 0,
                op: Op::Read(s, _),
            }) = code.last()
            {
                if dst == r {
                    code.pop();
                    value = Place::Slot(s)
                }
            }
            let s = self.slots.intern(key);
            if let Some(result) = &mut result {
                self.write(result, s, value, code)
            }
            let mut names = std::mem::take(&mut self.names);
            self.write(&mut names, s, value, code);
            self.names = names
        }
        Ok(match (output, result) {
            (Some(output), _) => Op::Project(self.node(output, code)?, Box::default()),
            (None, result) => self.record(&result.expect("no output"), true, Lookup::Env, code),
        })
    }

    /// The value of a name where two ways meet. Missing means never written.
    fn settle(&mut self, s: Slot, code: &mut Vec<Instruction>) -> (Reg, bool) {
        let maybe = self.names.field(s).is_none_or(Name::optional);
        let op = self.read(s, Lookup::Env, code);
        let r = self.put(op, code);
        if maybe {
            return (r, true);
        }
        (self.emit(Op::Given(r), code), false)
    }
    fn bind(&mut self, s: Slot, maybe: bool) -> Reg {
        let r = self.reserve();
        self.names
            .set(s, Name::new(Place::Reg(r, self.lifts.len()), maybe));
        r
    }
    pub(super) fn branch(
        &mut self,
        n: &'a Node<'a>,
        kind: Option<L>,
        test: Reg,
        yes: &'a Node<'a>,
        no: Option<&'a Node<'a>>,
    ) -> Result<Op, Error> {
        let before = self.names.clone();
        let mut yes = self.block(yes)?;
        let taken = std::mem::replace(&mut self.names, before.clone());
        let mut no = match no {
            Some(no) => self.block(no)?,
            None => Block {
                code: vec![],
                result: test,
            },
        };
        let other = std::mem::replace(&mut self.names, before);
        let mut names: Vec<_> = taken.fields.iter().map(|(s, _)| *s).collect();
        let more = other.fields.iter().map(|(s, _)| *s);
        names.extend(more.filter(|s| taken.field(*s).is_none()));
        if self.whole {
            names = vec![Slot::ROOT]
        }
        let mut merges = vec![];
        for s in names {
            match (taken.field(s), other.field(s)) {
                (Some(a), Some(b)) if a == b => {
                    self.names.set(s, a.clone());
                    continue;
                }
                _ if !self.outlives(s, n) => continue,
                _ => {}
            }
            let after = std::mem::replace(&mut self.names, taken.clone());
            let (a, left) = self.settle(s, &mut yes.code);
            self.names = other.clone();
            let (c, right) = self.settle(s, &mut no.code);
            self.names = after;
            merges.push((self.bind(s, left || right), a, c))
        }
        Ok(Op::Branch(
            test,
            Box::new(Branch {
                kind,
                yes,
                no,
                merges,
            }),
        ))
    }
    pub(super) fn iteration(
        &mut self,
        kind: Loop,
        args: &[&'a Node<'a>],
        sum: bool,
        code: &mut Vec<Instruction>,
    ) -> Result<Op, Error> {
        let arg = |i: usize| {
            args.get(i).copied().ok_or_else(|| Error::ArgumentNotFound {
                function: kind.to_string(),
                index: i,
            })
        };
        let input = self.node(arg(0)?, code)?;
        let input = self.own(input, code);
        let (inner, alias) = match arg(1)? {
            Node::Closure { body, alias } => (*body, *alias),
            n => (n, None),
        };
        let scope = self.slots.scope();
        let (before, draws) = (self.names.clone(), self.draws);
        self.scopes.push((scope, alias));
        self.lifts.push(vec![]);
        let written = self.written(inner);
        for &s in &written {
            let start = self.bind(s, true);
            self.starts.push((start, s, false))
        }
        let first = self.starts.len() - written.len();
        let mut body = self.block(inner)?;
        let mut ends = vec![];
        for (i, s) in written.into_iter().enumerate() {
            if self.outlives(s, inner) {
                ends.push((s, first + i, self.settle(s, &mut body.code)))
            }
        }
        self.scopes.pop();
        let mut lifts = self.lifts.pop().unwrap_or_default();
        self.names = before;
        let draws = self.draws - draws;
        let mut in_turn = draws > 1 || draws > 0 && kind.stop().is_some();
        let mut carries = vec![];
        for (s, start, (end, _)) in ends {
            let (before, maybe) = self.settle(s, code);
            let after = self.bind(s, maybe);
            let (start, _, used) = self.starts[start];
            if used {
                in_turn = true;
                lifts.push((start, after))
            }
            carries.push(Carry { before, after, end })
        }
        self.in_turn |= in_turn;
        // The items around these must then draw in turn as well.
        self.draws += usize::from(in_turn && draws > 0);
        Ok(Op::Iterate(Box::new(Iteration {
            kind,
            input,
            body,
            scope,
            sum,
            lifts,
            carries,
            in_turn,
        })))
    }
}
