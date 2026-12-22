use super::*;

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
        let site = self.sites;
        self.sites += 1;
        let mut uses_local = false;
        let mut environment = None;
        let mut projection = None;
        let mut ordered = false;
        let linked = self.code[id.0].as_ref().map_err(Clone::clone).map(|p| {
            ordered = p.ordered();
            self.effects += usize::from(p.observable());
            self.local_effects += usize::from(ordered);
            self.isolate |= !p.local_stores() && p.writes().next().is_some();
            let mut overrides = Vec::new();
            for (slot, path) in p.slots().iter() {
                if path.parent != Slot::ROOT {
                    continue;
                }
                if let Step::Field(key) = &path.step {
                    let address = match key.as_str() {
                        "$" => {
                            uses_local = true;
                            scope.dollar
                        }
                        "$nodes" => {
                            uses_local = true;
                            if scope.nodes.is_some() {
                                for dep in p.reads() {
                                    let lane::Access::Read(mut read) = dep.access else {
                                        continue;
                                    };
                                    if read == slot {
                                        self.history = true;
                                        continue;
                                    }
                                    let mut child = None;
                                    while p.slots()[read].parent != slot
                                        && !matches!(p.slots()[read].step, Step::Scope)
                                    {
                                        child = Some(read);
                                        read = p.slots()[read].parent
                                    }
                                    if p.slots()[read].parent != slot {
                                        continue;
                                    }
                                    let Step::Field(name) = &p.slots()[read].step else {
                                        self.history = true;
                                        continue;
                                    };
                                    if let Some(&source) = self.names.get(name.as_str()) {
                                        // A child's input has an extra $nodes member in
                                        // history. A static field can bypass that wrapper.
                                        let source = if Some(source) == self.nested_input {
                                            let Some((id, Step::Field(key))) =
                                                child.map(|id| (id, &p.slots()[id].step))
                                            else {
                                                self.history = true;
                                                continue;
                                            };
                                            if key.as_str() == "$nodes" {
                                                self.history = true;
                                                continue;
                                            }
                                            read = id;
                                            self.slots.field(source, key)
                                        } else {
                                            source
                                        };
                                        overrides.push((read, source));
                                        if self.inside_loop && !self.captures.contains(&source) {
                                            self.captures.push(source)
                                        }
                                    } else {
                                        self.history = true
                                    }
                                }
                            }
                            scope.nodes
                        }
                        _ => None,
                    };
                    if let Some(target) = address {
                        overrides.push((slot, target))
                    }
                }
            }
            let mut root = scope.input;
            if let Some(nodes) = scope.nodes {
                if p.reads()
                    .any(|d| matches!(d.access, lane::Access::Read(Slot::ROOT)))
                {
                    self.history = true;
                    uses_local = true;
                    root = self.slots.scope();
                    environment = Some(Environment {
                        target: root,
                        input: scope.input,
                        nodes,
                        dollar: scope.dollar,
                    });
                }
            }
            let mapping = self.slots.link_with(root, p.slots(), &overrides);
            projection = p.projection().map(|s| mapping[s]);
            mapping
        });
        Expr {
            id,
            site,
            predicate: None,
            binding: None,
            projection,
            ordered,
            uses_local,
            environment,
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
                    duplicates: 0,
                    keyed: false,
                    tests,
                    values,
                    needs: Vec::new(),
                }
            })
            .collect();
        let reference = reference.filter(|_| {
            inputs
                .iter()
                .filter_map(|f| f.source.as_ref())
                .any(|e| e.uses_local)
                || cases.iter().any(|row| {
                    row.values.iter().flatten().any(|e| e.uses_local)
                        || row.tests.iter().zip(&inputs).any(|(e, f)| {
                            f.source.is_none() && e.as_ref().is_some_and(|e| e.uses_local)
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
                        if seen[&(j, e.id)] > 1
                            && e.linked.is_ok()
                            && !e.ordered
                            && e.environment.is_none()
                        {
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
            mode,
            predicates,
            reference,
            inputs,
            outputs,
            cases,
            dispatch: None,
            group_values: false,
        }
    }
}
