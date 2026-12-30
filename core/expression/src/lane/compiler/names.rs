use super::{
    Block, Branch, Carry, Compiler, Error, Instruction, Iteration, Literal, Lookup, Loop, Node, Op,
    Overlay, Reg, Step, L,
};
use std::cell::{Cell as Count, RefCell};

/// The input and loop items never change, so a name can stand for a part of
/// them.
#[derive(Clone, PartialEq)]
enum Place {
    /// The number of loops around an item, or none, and a path from there.
    Path(usize, Vec<Step>),
    /// A register and the number of loops around it.
    Reg(Reg, usize),
}

/// A value and the fields written over it. With such fields it is a record,
/// whatever it was before.
#[derive(Clone, PartialEq)]
pub(super) struct Name {
    value: Place,
    maybe: bool,
    fields: Vec<(Step, Self)>,
}
impl Default for Name {
    fn default() -> Self {
        Self::new(Place::Path(0, vec![]), false)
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
    fn field(&self, key: &Step) -> Option<&Self> {
        self.fields.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    fn set(&mut self, key: &Step, name: Self) {
        match self.fields.iter_mut().find(|(k, _)| k == key) {
            Some((_, v)) => *v = name,
            None => self.fields.push((key.clone(), name)),
        }
    }
    /// One of the written names, or all of them as one.
    fn get(&self, key: &Option<Step>) -> Option<&Self> {
        key.as_ref().map_or(Some(self), |key| self.field(key))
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

/// An assignment binds a name to a register.
impl<'a> Compiler<'a> {
    /// The names assigned in a node. The order of all names is part of a
    /// value when the program reads `$root`, so that then counts as one name.
    pub(super) fn written(&mut self, n: &'a Node<'a>) -> Vec<Option<Step>> {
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
            let name = (!self.whole).then(|| Step::Field(name.into()));
            if !names.contains(&name) {
                names.push(name)
            }
        }
        names
    }
    pub(super) fn mentions(&self, key: &Option<Step>, n: &Node) -> isize {
        let count = Count::new(0);
        n.walk(|n| {
            count.set(match n {
                Node::Root => count.get() + 1,
                Node::Member {
                    node: Node::Root,
                    property: Node::String(_) | Node::Number(_),
                } => count.get() - 1,
                Node::Identifier(k) => {
                    let same = matches!(key, Some(Step::Field(name)) if name == k);
                    count.get() + isize::from(same)
                }
                _ => count.get(),
            })
        });
        count.get()
    }
    fn revisited(&self, key: &Option<Step>) -> bool {
        self.starts.iter().any(|(_, k, used)| k == key && *used)
    }
    /// Does anything after this node read what it writes to a name?
    fn outlives(&self, key: &Option<Step>, n: &'a Node<'a>) -> bool {
        key.is_none()
            || self.revisited(key)
            || self.mentions(key, self.root.unwrap_or(n)) > self.mentions(key, n)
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
    fn below(&mut self, place: &Place, rest: &[Step], mode: Lookup) -> Op {
        match place {
            Place::Path(depth, base) => {
                let path = [base, rest].concat();
                let mode = if *depth > 0 { Lookup::Env } else { mode };
                Op::Read(self.source(*depth, path), mode)
            }
            Place::Reg(r, depth) => Op::Project(self.bring(*r, *depth), rest.into()),
        }
    }
    /// Read a path as the assignments before this point left it.
    pub(super) fn read(
        &mut self,
        depth: usize,
        path: Vec<Step>,
        mode: Lookup,
        code: &mut Vec<Instruction>,
    ) -> Op {
        if mode == Lookup::Original || depth > 0 {
            return Op::Read(self.source(depth, path), mode);
        }
        let (mut name, mut rest) = (&self.names, &path[..]);
        while let Some(next) = rest.first().and_then(|key| name.field(key)) {
            (name, rest) = (next, &rest[1..])
        }
        let name = name.clone();
        match rest.first() {
            None => self.record(&name, false, mode, code),
            Some(Step::Index(_)) if !name.fields.is_empty() => Op::Literal(Literal::Null),
            _ => self.below(&name.value, rest, mode),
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
            return self.below(&name.value, &[], mode);
        }
        let base = self.below(&name.value, &[], Lookup::Env);
        let base = (self.put(base, code), name.maybe);
        let mut fields = Vec::with_capacity(name.fields.len());
        for (key, field) in &name.fields {
            let value = self.record(field, fixed, Lookup::Env, code);
            let value = self.put(value, code);
            if let Step::Field(k) = key {
                fields.push((k.clone(), value, field.optional()))
            }
        }
        Op::Overlay(Box::new(Overlay {
            base,
            fixed,
            fields,
        }))
    }
    fn write(
        &mut self,
        mut name: &mut Name,
        path: &[Step],
        value: Place,
        code: &mut Vec<Instruction>,
    ) {
        let (last, path) = path.split_last().expect("a name");
        for key in path {
            if name.field(key).is_none() {
                let value = match &name.value {
                    Place::Path(depth, base) => {
                        Place::Path(*depth, [&base[..], std::slice::from_ref(key)].concat())
                    }
                    place => {
                        let op = self.below(place, std::slice::from_ref(key), Lookup::Env);
                        Place::Reg(self.emit(op, code), self.lifts.len())
                    }
                };
                name.set(key, Name::new(value, true))
            }
            let next = name.fields.iter_mut().find(|(k, _)| k == key);
            name = &mut next.expect("opened field").1
        }
        name.set(last, Name::new(value, false))
    }
    pub(super) fn assignments(
        &mut self,
        list: &[(&'a Node<'a>, &'a Node<'a>)],
        output: Option<&'a Node<'a>>,
        code: &mut Vec<Instruction>,
    ) -> Result<Op, Error> {
        self.emit(Op::Writable, code);
        if self.stores {
            return self.store(list, output, code);
        }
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
                    let (depth, path) = self.paths[s.index()].clone();
                    value = Place::Path(depth, path)
                }
            }
            let path = Self::keys(key);
            if let Some(result) = &mut result {
                self.write(result, &path, value.clone(), code)
            }
            let mut names = std::mem::take(&mut self.names);
            self.write(&mut names, &path, value, code);
            self.names = names
        }
        Ok(match (output, result) {
            (Some(output), _) => Op::Project(self.node(output, code)?, Box::default()),
            (None, result) => self.record(&result.expect("no output"), true, Lookup::Env, code),
        })
    }

    /// As above where records have other names: a path is written into the
    /// record that was assigned, while all names go on in a copy.
    fn store(
        &mut self,
        list: &[(&'a Node<'a>, &'a Node<'a>)],
        output: Option<&'a Node<'a>>,
        code: &mut Vec<Instruction>,
    ) -> Result<Op, Error> {
        let record = self.emit(Op::Object(Box::default()), code);
        for (key, v) in list {
            let Node::String(key) = key else {
                return Err(Error::UnexpectedAssignedObject);
            };
            let value = self.node(v, code)?;
            let value = self.emit(Op::Given(value), code);
            if key.contains('.') {
                let all = self.read(0, vec![], Lookup::Env, code);
                let all = self.put(all, code);
                let all = self.emit(Op::Insert(all, (*key).into(), value), code);
                self.names = Name::new(Place::Reg(all, self.lifts.len()), false)
            } else {
                let place = Place::Reg(value, self.lifts.len());
                let name = Step::Field((*key).into());
                self.names.set(&name, Name::new(place, false))
            }
            self.emit(Op::Store(record, (*key).into(), value), code);
            self.stored += 1
        }
        let result = output.map_or(Ok(record), |output| self.node(output, code))?;
        Ok(Op::Project(result, Box::default()))
    }

    /// The value of a name where two ways meet. Missing means never written.
    fn settle(&mut self, key: &Option<Step>, code: &mut Vec<Instruction>) -> (Reg, bool) {
        let maybe = self.names.get(key).is_none_or(Name::optional);
        let op = self.read(0, key.iter().cloned().collect(), Lookup::Env, code);
        let r = self.put(op, code);
        if maybe {
            return (r, true);
        }
        (self.emit(Op::Given(r), code), false)
    }
    fn bind(&mut self, key: &Option<Step>, maybe: bool) -> Reg {
        let r = self.reserve();
        let name = Name::new(Place::Reg(r, self.lifts.len()), maybe);
        match key {
            Some(key) => self.names.set(key, name),
            None => self.names = name,
        }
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
        let mut names: Vec<_> = taken.fields.iter().map(|(k, _)| Some(k.clone())).collect();
        let more = other
            .fields
            .iter()
            .filter(|(k, _)| taken.field(k).is_none());
        names.extend(more.map(|(k, _)| Some(k.clone())));
        if self.whole {
            names = vec![None]
        }
        let mut merges = vec![];
        for key in &names {
            match (taken.get(key), other.get(key)) {
                (Some(a), Some(b)) if a == b => {
                    match key {
                        Some(key) => self.names.set(key, a.clone()),
                        None => self.names = a.clone(),
                    }
                    continue;
                }
                _ if !self.outlives(key, n) => continue,
                _ => {}
            }
            let after = std::mem::replace(&mut self.names, taken.clone());
            let (a, left) = self.settle(key, &mut yes.code);
            self.names = other.clone();
            let (c, right) = self.settle(key, &mut no.code);
            self.names = after;
            merges.push((self.bind(key, left || right), a, c))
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
        let (before, draws, stored) = (self.names.clone(), self.draws, self.stored);
        self.scopes.push(alias);
        self.lifts.push(vec![]);
        let written = self.written(inner);
        for key in &written {
            let start = self.bind(key, true);
            self.starts.push((start, key.clone(), false))
        }
        let first = self.starts.len() - written.len();
        let mut body = self.block(inner)?;
        let mut ends = vec![];
        for (i, key) in written.into_iter().enumerate() {
            if self.outlives(&key, inner) {
                let end = self.settle(&key, &mut body.code);
                ends.push((key, first + i, end))
            }
        }
        self.scopes.pop();
        let mut lifts = self.lifts.pop().unwrap_or_default();
        self.names = before;
        let draws = self.draws - draws;
        let mut in_turn = self.stored > stored || draws > 1 || draws > 0 && kind.stop().is_some();
        let mut carries = vec![];
        for (key, start, (end, _)) in ends {
            let (before, maybe) = self.settle(&key, code);
            let after = self.bind(&key, maybe);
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
            sum,
            lifts,
            carries,
            in_turn,
        })))
    }
}
