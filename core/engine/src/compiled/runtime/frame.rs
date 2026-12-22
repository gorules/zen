use super::transform::Item;
use crate::compiled::{
    access::Write,
    compiler::Expr,
    program::*,
    trace::{Facts, ResultField},
    Selection,
};
use std::sync::Arc;
use zen_expression::{context::EvaluationContext, IsolateError, Scope, Variable};

#[derive(Default)]
pub(crate) struct Change {
    pub skip: bool,
    pub temporary: Option<Arc<str>>,
    pub member: Option<Variable>,
    pub deferred: Vec<(Write, Option<Variable>)>,
    pub choice: Choice,
    pub error: Option<(Arc<str>, IsolateError)>,
    pub writes: Vec<(Arc<str>, serde_json::Value)>,
}
#[derive(Default)]
pub(crate) enum Choice {
    #[default]
    None,
    Tests(Vec<bool>),
    First {
        arm: Option<usize>,
        tests: Vec<bool>,
    },
    Cells {
        hits: Vec<usize>,
        cells: Vec<(usize, FieldId)>,
        bits: Vec<u8>,
    },
}
impl Choice {
    pub fn dependencies(&self, width: usize, mut add: impl FnMut(usize)) {
        match self {
            Self::First { arm: Some(i), .. } => add(*i),
            Self::Cells { cells, .. } => {
                for (row, col) in cells {
                    add(row * width + col.0)
                }
            }
            _ => {}
        }
    }
}
impl Change {
    pub fn fail(&mut self, text: &Arc<str>, e: IsolateError) {
        self.error.get_or_insert_with(|| (text.clone(), e));
    }
    pub fn write(&mut self, store: &Variable, path: &Write, value: Variable, trace: bool) {
        if path.is_empty() {
            return;
        }
        if trace {
            self.writes.push((path.key.clone(), value.to_value()))
        }
        if path.parts().len() > 1 {
            if zen_expression::DateValue::is(&value) {
                let root = &path.parts()[0];
                if let Variable::Object(fields) = store {
                    let mut fields = fields.borrow_mut();
                    if matches!(fields.get_str(root), Some(Variable::Null)) {
                        self.temporary = Some(root.clone());
                        fields.insert_str(root, Variable::empty_object());
                    }
                }
            }
            if self
                .member
                .as_ref()
                .is_some_and(|v| path.cycles(v, &value, 1) || path.cycles(store, &value, 0))
            {
                self.deferred.push((path.clone(), path.get(store)));
                path.insert(store, value.deep_clone());
                return;
            }
        }
        path.publish(store, value);
    }
}

pub(crate) enum Destination<'a> {
    Route(&'a mut [Routes]),
    Create(&'a mut [Item]),
    Update(&'a mut [Change]),
}
pub(crate) struct Frame<'a> {
    pub scopes: &'a mut [Scope],
    pub cx: &'a EvaluationContext,
    pub trace: bool,
}
impl Instruction {
    pub fn execute(&self, frame: &mut Frame, mut dest: Destination) {
        match self {
            Self::Assign(a) => a.execute(frame, &mut dest),
            Self::Switch(s) => match dest {
                Destination::Create(_) | Destination::Route(_) => s.select(frame, dest, false),
                Destination::Update(changes) => s.publish(frame, changes),
            },
            Self::Assert(a) => {
                if let Destination::Update(changes) = dest {
                    a.execute(frame, changes)
                }
            }
            _ => unreachable!("control transfers are handled by the scheduler"),
        }
    }
}
impl Assignment {
    pub fn error(&self, stage: usize) -> String {
        let text = self
            .fields
            .get(stage)
            .or_else(|| self.fields.last())
            .map_or("", |f| &*f.value);
        format!("Failed to evaluate expression: \"{text}\"")
    }
    fn execute(&self, frame: &Frame, dest: &mut Destination) {
        if let Destination::Create(items) = dest {
            for item in items.iter_mut() {
                item.value = Variable::empty_object();
                if frame.trace {
                    item.facts = Facts::Results {
                        fields: Vec::with_capacity(self.fields.len()),
                        repeated: self.repeated,
                    }
                }
            }
        }
        if self.fields.is_empty()
            || self.fields[0].value.is_empty()
            || self.fields[0].path.is_empty()
        {
            return;
        }
        let projection = match &self.projection {
            Ok(p) => p,
            Err(e) => {
                match dest {
                    Destination::Route(_) => unreachable!(),
                    Destination::Create(out) => {
                        for row in out.iter_mut() {
                            *row = Item::fail(e)
                        }
                    }
                    Destination::Update(out) => {
                        for row in out.iter_mut() {
                            row.fail(&self.fields[0].value, e.into())
                        }
                    }
                }
                return;
            }
        };
        let mask = match dest {
            Destination::Update(out) if out.iter().any(|c| c.skip) => {
                Some(out.iter().map(|c| !c.skip).collect::<Vec<_>>())
            }
            _ => None,
        };
        projection.project(
            frame.scopes,
            frame.cx,
            frame.trace,
            mask.as_deref(),
            |i, result| match dest {
                Destination::Route(_) => unreachable!(),
                Destination::Create(items) => {
                    let item = &mut items[i];
                    let mut values = match result {
                        Ok(v) => v,
                        Err((stage, _)) => {
                            item.facts = Facts::None;
                            item.error = Some(self.error(stage));
                            return;
                        }
                    };
                    if self.assembled {
                        item.value = values.pop().unwrap_or_default()
                    }
                    for (field, v) in self.fields.iter().zip(values) {
                        if let Facts::Results { fields, .. } = &mut item.facts {
                            fields.push(ResultField {
                                id: field.id.clone(),
                                key: field.path.key.clone(),
                                value: v.to_value(),
                            });
                        }
                        if !self.assembled {
                            field.path.insert(&item.value, v)
                        }
                    }
                }
                Destination::Update(out) => match result {
                    Ok(values) => {
                        for (field, v) in self.fields.iter().zip(values) {
                            out[i].write(frame.scopes[i].base(), &field.path, v, frame.trace)
                        }
                    }
                    Err((stage, e)) => out[i].fail(&self.fields[stage].value, e),
                },
            },
        );
    }
}
impl Frame<'_> {
    pub fn assign(&self, expr: &Expr, path: &Write, rows: Selection, changes: &mut [Change]) {
        expr.evaluate(self.scopes, rows, self.cx, |i, r| match r {
            Ok(v) => changes[i].write(self.scopes[i].base(), path, v, self.trace),
            Err(e) => changes[i].fail(&expr.source, e),
        });
    }
}
impl Assertion {
    fn execute(&self, frame: &Frame, changes: &mut [Change]) {
        let mut live = crate::compiled::access::Active::new(changes.len());
        live.retain(|i| !changes[i].skip);
        for c in changes.iter_mut() {
            c.choice = Choice::Tests(Vec::with_capacity(self.conditions.len()));
        }
        for cond in &self.conditions {
            cond.test
                .evaluate(frame.scopes, live.selection(), frame.cx, |i, r| match r {
                    Ok(v) => {
                        if let Choice::Tests(t) = &mut changes[i].choice {
                            t.push(v.as_bool().unwrap_or(false))
                        }
                    }
                    Err(e) => changes[i].fail(&cond.test.source, e),
                });
            live.retain(|i| changes[i].error.is_none());
        }
        for i in live.selection() {
            let Choice::Tests(t) = &changes[i].choice else {
                unreachable!()
            };
            let v = self.fold(t);
            changes[i].write(
                frame.scopes[i].base(),
                &self.path,
                Variable::Bool(v),
                frame.trace,
            );
        }
    }
    fn fold(&self, results: &[bool]) -> bool {
        use Operator::{And, Or};
        let mut stack = smallvec::SmallVec::<[(Option<bool>, Operator); 8]>::new();
        let mut state = (None, And);
        let combine = |(v, op), b| match (v, op) {
            (None, _) => b,
            (Some(a), And) => a && b,
            (Some(a), Or) => a || b,
        };
        for (c, &pass) in self.conditions.iter().zip(results) {
            while stack.len() < c.depth as usize {
                stack.push(state);
                state = (None, And)
            }
            while stack.len() > c.depth as usize {
                if let Some(parent) = stack.pop() {
                    state.0 = Some(combine(parent, state.0.unwrap_or(false)));
                }
            }
            state = (Some(combine(state, pass)), c.op);
        }
        stack
            .into_iter()
            .rev()
            .fold(state.0.unwrap_or(false), |v, parent| combine(parent, v))
    }
}
