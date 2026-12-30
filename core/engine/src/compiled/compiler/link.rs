use super::{
    lane, Arc, Assignment, Bindings, Case, Code, Compiler, DecisionTableInputField, Edge, Expr,
    ExprId, ExpressionKind, Field, HashMap, Input, Lookup, Mode, Name, Node, Op, Published, Scope,
    Slot, Slots, Step, Switch, Target,
};
use lane::Names;
use std::collections::hash_map::Entry;

/// The slots which the names of one expression lead to.
struct Linked<'s, 'g> {
    scope: Scope<'g>,
    slots: &'s mut Slots,
    dollar: bool,
    context: bool,
    history: Vec<(Slot, Box<[Step]>)>,
}
impl Names for Linked<'_, '_> {
    fn root(&self) -> Slot {
        self.scope.input
    }
    fn record(&self) -> Option<Slot> {
        self.scope.record
    }
    fn slot(&mut self, path: &[Step]) -> Slot {
        let Scope {
            input,
            dollar,
            nodes,
            ..
        } = self.scope;
        let Some((head, rest)) = path.split_first() else {
            return input;
        };
        let named = |name: &str| matches!(head, Step::Field(key) if key == name);
        self.context |= named("$") || named("$nodes");
        let (base, rest) = match (dollar, nodes) {
            (Some(dollar), _) if named("$") => {
                self.dollar = true;
                (dollar, rest)
            }
            (_, Some(nodes)) if named("$nodes") => match nodes.locate(rest) {
                Some(place) => place,
                None => {
                    let slot = self.slots.below(nodes.slot, rest);
                    if self.history.iter().all(|(s, _)| *s != slot) {
                        self.history.push((slot, rest.into()))
                    }
                    return slot;
                }
            },
            (_, Some(nodes)) if nodes.fields && !named("$") => (nodes.version(input, head), path),
            _ => (input, path),
        };
        self.slots.below(base, rest)
    }
}

impl Published<'_> {
    /// The output a name stands for, if every row has it. A name that others
    /// share counts where all of them run one after the other.
    fn output(&self, name: &str) -> Option<Slot> {
        let line: Vec<_> = Edge::line(self.edges, self.nodes).collect();
        let entry = self.nodes.first().filter(|n| {
            matches!(n.op, Op::Input(_)) && !line.iter().any(|known| std::ptr::eq(*known, *n))
        });
        let line = line.into_iter().chain(entry);
        let mut named = line.filter(|n| *n.model.name == *name).map(|n| n.output);
        let nearest = named.next()?;
        (named.count() + 1 == self.occurrences[name]).then_some(nearest)
    }
    /// The version of the input in which a field was written last.
    pub(super) fn version(&self, input: Slot, field: &Step) -> Slot {
        let kept =
            |n: &&Node| n.carries() && n.changes.as_ref().is_some_and(|keys| !keys.contains(field));
        let line = Edge::line(self.edges, self.nodes).take_while(kept);
        line.fold(input, |s, n| if n.output == s { n.input } else { s })
    }
    /// The slot of a node named in `$nodes`, and the rest of the path. What
    /// depends on the row has none.
    fn locate<'p>(&self, path: &'p [Step]) -> Option<(Slot, &'p [Step])> {
        let (Step::Field(name), rest) = path.split_first()? else {
            return None;
        };
        // Item rows need the parent mapping.
        let output = self.output(name).filter(|_| !self.items)?;
        // The child input has a virtual field for its parent's history.
        let own = matches!(rest.first(), Some(Step::Field(key)) if key != "$nodes");
        (own || self.nested_input != Some(output)).then_some((output, rest))
    }
}

impl Code {
    fn new(
        id: ExprId,
        source: &Name,
        kind: ExpressionKind,
        steps: bool,
        scope: Scope,
        slots: &mut Slots,
    ) -> Self {
        let mut names = Linked {
            scope,
            slots,
            dollar: false,
            context: false,
            history: vec![],
        };
        let program = lane::Program::linked(source, kind, steps, &mut names);
        let whole = (scope.nodes.is_some() || scope.dollar.is_some())
            && program.as_ref().is_ok_and(lane::Program::whole);
        let Linked {
            dollar,
            context,
            history,
            ..
        } = names;
        let records = (whole || !history.is_empty()).then(|| {
            Box::new(Bindings {
                root: whole.then_some(scope.input),
                dollar: scope.dollar,
                history,
            })
        });
        Self {
            id,
            source: source.clone(),
            program,
            uses_dollar: dollar || whole && scope.dollar.is_some(),
            reads_context: context || whole,
            records,
        }
    }
}

impl Compiler {
    pub(super) fn assignment(
        &mut self,
        scope: Scope,
        root: Slot,
        key: &Name,
        value: &Name,
    ) -> Assignment {
        Assignment {
            target: self.target(root, key),
            source: self.expression(scope, value),
        }
    }
    pub fn path(&mut self, root: Slot, path: &str) -> Slot {
        path.split('.').fold(root, |p, k| self.slots.field(p, k))
    }
    pub fn target(&mut self, root: Slot, path: &Name) -> Target {
        Target {
            slot: self.path(root, path),
            path: path.clone(),
        }
    }
    pub(super) fn widen(&mut self, list: Slot, item: Slot) {
        let step = self.slots[list].step.clone();
        let named = matches!(step, Step::Field(_));
        for program in self.code.iter().flat_map(|code| &code.program) {
            let mut reads = program.reads();
            if reads.any(|s| s == list || named && self.slots[s].step == step) {
                for path in program.items() {
                    self.slots.below(item, path);
                }
            }
        }
    }
    pub fn expression(&mut self, scope: Scope, source: &Name) -> Expr {
        self.compile(scope, source, ExpressionKind::Standard)
    }
    /// Equal expressions of one place are compiled once.
    fn compile(&mut self, mut scope: Scope, source: &Name, kind: ExpressionKind) -> Expr {
        let local = kind == ExpressionKind::Unary || source.contains('$');
        scope.dollar = scope.dollar.filter(|_| local);
        let view = scope.nodes.map(|n| (n.slot, n.nodes.len()));
        let place = (scope.input, scope.dollar, view);
        let code = match self.ids.entry((source.clone(), kind.clone(), place)) {
            Entry::Occupied(known) => self.code[known.get().0].clone(),
            Entry::Vacant(entry) => {
                let id = *entry.insert(ExprId(self.code.len()));
                let steps = self.steps && kind == ExpressionKind::Standard;
                let code = Arc::new(Code::new(id, source, kind, steps, scope, &mut self.slots));
                self.code.push(code.clone());
                code
            }
        };
        self.sites += 1;
        self.effects += usize::from(code.draws());
        code
    }

    pub fn table(
        &mut self,
        scope: Scope,
        mode: Mode,
        inputs: &[DecisionTableInputField],
        outputs: Vec<Field>,
        rules: &[HashMap<Name, Name>],
        lookup: impl FnOnce() -> Option<Lookup>,
    ) -> Switch {
        let reference = matches!(mode, Mode::First | Mode::Collect).then(|| self.slots.scope());
        let scope = Scope {
            dollar: reference,
            ..scope
        };
        let fields = inputs;
        let mut inputs = Vec::<Input>::with_capacity(fields.len());
        for (j, field) in fields.iter().enumerate() {
            let first = fields.iter().position(|f| f.field == field.field);
            let first = first.filter(|_| field.field.is_some()).unwrap_or(j);
            inputs.push(Input {
                id: field.id.clone(),
                source: field.field.as_ref().map(|s| self.expression(scope, s)),
                slot: match inputs.get(first) {
                    Some(known) => known.slot,
                    None => self.slots.scope(),
                },
                first,
            })
        }
        let cases: Vec<_> = rules
            .iter()
            .map(|rule| {
                let tests = inputs
                    .iter()
                    .map(|input| {
                        let source = rule.get(&input.id).filter(|s| !s.is_empty())?;
                        let unary = input.source.is_some();
                        Some(self.compile(
                            Scope {
                                dollar: unary.then_some(input.slot).or(reference),
                                ..scope
                            },
                            source,
                            match unary {
                                true => ExpressionKind::Unary,
                                false => ExpressionKind::Standard,
                            },
                        ))
                    })
                    .collect();
                let values = outputs
                    .iter()
                    .map(|out| {
                        rule.get(&out.id)
                            .filter(|s| !s.is_empty())
                            .map(|s| self.expression(scope, s))
                    })
                    .collect();
                Case {
                    tests,
                    values,
                    ..Default::default()
                }
            })
            .collect();
        let reference = reference.filter(|_| {
            inputs
                .iter()
                .filter_map(|f| f.source.as_ref())
                .any(|e| e.uses_dollar)
                || cases.iter().any(|row| {
                    row.values.iter().flatten().any(|e| e.uses_dollar)
                        || row.tests.iter().zip(&inputs).any(|(e, f)| {
                            f.source.is_none() && e.as_ref().is_some_and(|e| e.uses_dollar)
                        })
                })
        });
        let reference = reference.map(|dollar| (dollar, self.slots.field(scope.input, "$")));
        let told = reference.is_some() || mode == Mode::Fields;
        Switch {
            reference,
            lookup: told.then(lookup).flatten(),
            inputs,
            outputs,
            mode,
            cases,
            ..Default::default()
        }
    }
}
