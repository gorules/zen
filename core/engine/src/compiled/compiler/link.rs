use super::*;

struct Links {
    mapping: Mapping,
    dollar: bool,
    context: bool,
    records: Option<Box<Bindings>>,
}

type Aliases = smallvec::SmallVec<[(Slot, Slot); 4]>;

impl Published<'_> {
    fn bind(self, history: Slot, local: &Slots, slots: &mut Slots, aliases: &mut Aliases) {
        aliases.push((history, self.slot));
        if self.items {
            return; // Item rows need the parent mapping.
        }
        for &name in local.children(history) {
            let Step::Field(k) = &local[name].step else {
                continue;
            };
            let Some(&target) = self.names.get(k.as_str()) else {
                continue;
            };
            if self.nested_input != Some(target) {
                aliases.push((name, target));
                continue;
            }
            // The child input has a virtual field for its parent's history.
            for &field in local.children(name) {
                if let Step::Field(key) = &local[field].step {
                    if key.as_str() != "$nodes" {
                        aliases.push((field, slots.field(target, key)));
                    }
                }
            }
        }
    }

    fn path(self, slots: &Slots, mut target: Slot) -> Option<Box<[Step]>> {
        if target != self.slot && !slots.ancestors(target).any(|s| s == self.slot) {
            return None;
        }
        let mut path = Vec::new();
        while target != self.slot {
            let step = &slots[target];
            path.push(step.step.clone());
            target = step.parent;
        }
        path.reverse();
        Some(path.into_boxed_slice())
    }
}

impl Scope<'_> {
    fn link(self, program: &lane::Program, slots: &mut Slots) -> Links {
        let local = program.slots();
        let mut aliases = Aliases::new();
        let input = local.get(Slot::ROOT, Step::Field("$".into()));
        let history_slot = local.get(Slot::ROOT, Step::Field("$nodes".into()));
        let mut context = input.is_some() || history_slot.is_some();
        let mut dollar = input.is_some() && self.dollar.is_some();
        if let Some(pair) = input.zip(self.dollar) {
            aliases.push(pair);
        }
        if let Some((slot, nodes)) = history_slot.zip(self.nodes) {
            nodes.bind(slot, local, slots, &mut aliases);
        }
        let mapping = slots.link_with(self.input, local, &aliases);
        let mut root = (context && !program.local_stores() && program.writes().next().is_some())
            .then_some(self.input);
        let mut history = vec![];
        if self.nodes.is_some() || self.dollar.is_some() {
            for dep in program.reads() {
                let lane::Access::Read(s) = dep.access else {
                    continue;
                };
                if s == Slot::ROOT {
                    root = Some(self.input);
                    dollar |= self.dollar.is_some();
                    context = true;
                } else if let Some(nodes) = self.nodes.filter(|_| history_slot.is_some()) {
                    if let Some(path) = nodes.path(slots, mapping[s]) {
                        history.push((s, path));
                    }
                }
            }
        }
        let records = (root.is_some() || !history.is_empty()).then(|| {
            Box::new(Bindings {
                root,
                dollar: self.dollar,
                history,
            })
        });
        Links {
            mapping,
            dollar,
            context,
            records,
        }
    }
}

impl Compiler {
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
        for code in self.code.iter().flatten() {
            let slots = code.slots();
            let step = &self.slots[list].step;
            let mut reads = code.reads().filter_map(|d| match d.access {
                lane::Access::Read(s) => Some(s),
                _ => None,
            });
            if reads.any(|s| slots[s].step == *step) {
                for (scope, path) in slots.iter().skip(1) {
                    if matches!(path.step, Step::Scope) {
                        self.slots.adopt(item, scope, &slots.fields(scope))
                    }
                }
            }
        }
    }
    pub fn expression(&mut self, scope: Scope, source: &Name) -> Expr {
        self.compile(scope, source, false)
    }
    fn compile(&mut self, scope: Scope, source: &Name, unary: bool) -> Expr {
        let form = if unary { Form::Unary } else { Form::Standard };
        let id = *self.ids.entry((source.clone(), form)).or_insert_with(|| {
            let id = ExprId(self.code.len());
            self.code.push(match form {
                Form::Unary => lane::Program::unary(source),
                Form::Standard if self.steps => lane::Program::standard_with_steps(source),
                Form::Standard => lane::Program::standard(source),
            });
            id
        });
        self.sites += 1;
        let mut uses_dollar = false;
        let mut reads_context = false;
        let mut records = None;
        let mut projection = None;
        let mut ordered = false;
        let linked = self.code[id.0].as_ref().map_err(Clone::clone).map(|p| {
            ordered = p.ordered_with_frozen_time();
            self.effects += usize::from(p.draws());
            self.local_effects += usize::from(ordered);
            self.isolate |= p.mutates_aliases();
            let links = scope.link(p, &mut self.slots);
            uses_dollar = links.dollar;
            reads_context = links.context;
            records = links.records;
            let mapping = links.mapping;
            if records.is_none() {
                projection = p.facts.projection.map(|s| mapping[s]);
            }
            mapping
        });
        Expr {
            id,
            predicate: None,
            projection,
            ordered,
            uses_dollar,
            reads_context,
            records,
            source: source.clone(),
            linked,
        }
    }

    pub fn table(
        &mut self,
        scope: Scope,
        mode: Mode,
        inputs: &[DecisionTableInputField],
        outputs: Vec<Field>,
        rules: &[HashMap<Name, Name>],
    ) -> Switch {
        let before = self.local_effects;

        for field in outputs.iter().filter(|f| f.collect) {
            self.slots.collection(field.target.slot, std::iter::empty());
        }
        let reference = matches!(mode, Mode::First | Mode::Collect).then(|| self.slots.scope());
        let scope = Scope {
            dollar: reference,
            ..scope
        };
        let inputs: Vec<_> = inputs
            .iter()
            .map(|field| {
                let source = field.field.as_ref().map(|s| self.expression(scope, s));
                let slot = self.slots.scope();
                Input {
                    id: field.id.clone(),
                    source,
                    slot,
                }
            })
            .collect();
        let mut cases: Vec<_> = rules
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
                            unary,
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
        // Tests in the same input column share a stable binding for one
        // selection phase. Exclude mutable tables and the changing local $.
        let mut predicates = 0;
        if self.local_effects == before && reference.is_none() {
            let mut seen: HashMap<(usize, ExprId), usize> = HashMap::default();
            for case in &cases {
                for (j, test) in case.tests.iter().enumerate() {
                    if let Some(e) = test {
                        *seen.entry((j, e.id)).or_default() += 1;
                    }
                }
            }
            let mut groups = HashMap::default();
            for case in &mut cases {
                for (j, test) in case.tests.iter_mut().enumerate() {
                    if let Some(e) = test {
                        if seen[&(j, e.id)] > 1 && e.linked.is_ok() && !e.ordered {
                            e.predicate = Some(*groups.entry((j, e.id)).or_insert_with(|| {
                                predicates += 1;
                                predicates - 1
                            }));
                        }
                    }
                }
            }
        }
        if predicates > 0 && mode == Mode::First {
            for i in (1..cases.len()).rev() {
                if cases[i]
                    .tests
                    .iter()
                    .zip(&cases[i - 1].tests)
                    .all(|(a, b)| match (a, b) {
                        (None, None) => true,
                        (Some(a), Some(b)) => a.predicate.is_some() && a.predicate == b.predicate,
                        _ => false,
                    })
                {
                    cases[i - 1].duplicates = cases[i].duplicates + 1
                }
            }
        }
        Switch {
            predicates,
            reference,
            inputs,
            outputs,
            mode,
            cases,
            ..Default::default()
        }
    }
}
