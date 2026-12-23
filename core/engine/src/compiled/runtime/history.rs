//! A borrowed view of the outputs published before a graph visit. A linked
//! child shares storage. A new row domain changes only the row mapping.
use super::scheduler::{Outcomes, Route};
use super::*;
use lane::Projection;
use std::cell::{Cell as Counter, RefCell};

pub(super) trait History {
    fn read(
        &self,
        data: &Storage,
        row: usize,
        path: &[Step],
        request: Projection,
        whole: &Counter<usize>,
    ) -> Option<Variable>;
}
pub(super) struct Known {
    path: Box<[Step]>,
    parent: usize,
    value: Variable,
}

pub(super) struct Rows<'s, 'a> {
    pub view: &'s dyn History,
    pub data: &'s Storage<'a>,
    pub rows: &'s [usize],
    /// The items of one parent share what they read from its history.
    pub last: RefCell<Vec<Known>>,
}
impl History for Rows<'_, '_> {
    fn read(
        &self,
        _: &Storage,
        row: usize,
        path: &[Step],
        request: Projection,
        whole: &Counter<usize>,
    ) -> Option<Variable> {
        let parent = self.rows[row];
        let field;
        let path = match request {
            Projection::Value => path,
            Projection::Field(k) if path.is_empty() => {
                field = [Step::Field(k.into())];
                &field
            }
            _ => return self.view.read(self.data, parent, path, request, whole),
        };
        let mut last = self.last.borrow_mut();
        if let Some(i) = last.iter().position(|k| *k.path == *path) {
            if last[i].parent == parent {
                return Some(last[i].value.clone());
            }
            last.swap_remove(i);
        }
        let read = Projection::Value;
        let value = self.view.read(self.data, parent, path, read, whole)?;
        last.push(Known {
            path: path.into(),
            parent,
            value: value.clone(),
        });
        Some(value)
    }
}

pub(super) struct Published<'s> {
    pub graph: &'s Graph,
    pub routes: &'s [Route],
    pub outcomes: &'s Outcomes,
    pub current: usize,
    pub parent: Option<&'s dyn History>,
}
impl Published<'_> {
    fn visible(&self, row: usize) -> impl DoubleEndedIterator<Item = &Node> {
        self.graph
            .nodes
            .iter()
            .enumerate()
            .filter(move |(i, n)| {
                if self.graph.straight {
                    *i < self.current
                } else {
                    *i != self.current
                        && self.routes[*i].published(n, row)
                        && self.outcomes.before(row, *i, self.current)
                }
            })
            .map(|(_, n)| n)
    }
    fn value(
        &self,
        data: &Storage,
        row: usize,
        node: &Node,
        path: &[Step],
        whole: &Counter<usize>,
    ) -> Variable {
        // Project a linked field before asking Storage for a patched parent.
        if !path.is_empty() && !matches!(&path[0], Step::Field(k) if k.as_str()=="$nodes") {
            if let Some(field) = path
                .iter()
                .try_fold(node.output, |s, step| data.layout().get(s, step.clone()))
            {
                return data.at(field, row).materialize();
            }
        }
        let mut value = data.observe(node.output, row);
        if let Some(parent) = self.parent.filter(|_| matches!(node.op, Op::Input(_))) {
            if path.is_empty() {
                let v = value.materialize().depth_clone(1);
                if v.is_object() {
                    let nodes = parent
                        .read(data, row, &[], Projection::Value, whole)
                        .expect("parent history");
                    v.dot_insert("$nodes", nodes);
                }
                return v;
            }
            if matches!(&path[0],Step::Field(k) if k.as_str()=="$nodes") && value.is_record() {
                return parent
                    .read(data, row, &path[1..], Projection::Value, whole)
                    .expect("parent path");
            }
        }
        for step in path {
            value = value.project(step);
        }
        value.materialize()
    }
}
impl History for Published<'_> {
    fn read(
        &self,
        data: &Storage,
        row: usize,
        path: &[Step],
        request: Projection,
        whole: &Counter<usize>,
    ) -> Option<Variable> {
        let (name, rest) = match (path, request) {
            ([], Projection::Field(k)) => (k, &[][..]),
            ([Step::Field(k), rest @ ..], Projection::Value) => (k.as_str(), rest),
            ([], Projection::Keys) => {
                let mut keys = Vec::new();
                for node in self.visible(row) {
                    let k = node.model.name.as_ref();
                    if !keys.iter().any(|v: &Variable| v.as_str() == Some(k)) {
                        keys.push(Variable::String(k.into()));
                    }
                }
                return Some(Variable::from_array(keys));
            }
            ([], Projection::Value) => {
                whole.set(whole.get() + 1);
                let history = Variable::empty_object();
                let object = history.as_object().expect("object");
                let mut map = object.borrow_mut();
                for n in self.visible(row) {
                    map.insert(
                        n.model.name.as_ref().into(),
                        self.value(data, row, n, &[], whole),
                    );
                }
                drop(map);
                return Some(history);
            }
            (_, Projection::Value) => return Some(Variable::Null),
            _ => return None,
        };
        Some(
            self.visible(row)
                .rev()
                .find(|n| n.model.name.as_ref() == name)
                .map_or(Variable::Null, |n| self.value(data, row, n, rest, whole)),
        )
    }
}

pub(super) struct Records<'s, 'a> {
    pub bindings: &'s Bindings,
    pub data: &'s Storage<'a>,
    pub history: Option<&'s dyn History>,
    pub whole: &'s Counter<usize>,
}
impl lane::Records for Records<'_, '_> {
    fn is_record(&self, slot: Slot, row: usize) -> bool {
        if slot == Slot::ROOT {
            self.bindings
                .root
                .is_some_and(|s| self.data.observe(s, row).is_record())
        } else {
            self.history.is_some()
                && self
                    .bindings
                    .history
                    .iter()
                    .any(|(s, path)| *s == slot && path.is_empty())
        }
    }

    fn project(&self, slot: Slot, row: usize, request: Projection) -> Option<Variable> {
        if slot != Slot::ROOT {
            let (_, path) = self.bindings.history.iter().find(|(s, _)| *s == slot)?;
            return self
                .history?
                .read(self.data, row, path, request, self.whole);
        }
        let base = self.data.observe(self.bindings.root?, row);
        if !base.is_record() {
            return None;
        }
        let dollar = || {
            self.bindings
                .dollar
                .map(|s| self.data.observe(s, row))
                .filter(|v| !matches!(v, Cell::Missing))
        };
        let nodes = || {
            self.history?
                .read(self.data, row, &[], Projection::Value, self.whole)
        };
        if let Projection::Field(k) = request {
            return match k {
                "$nodes" if self.history.is_some() => nodes(),
                "$" if dollar().is_some() => dollar().map(|v| v.materialize()),
                _ => Some(base.field(k).materialize()),
            };
        }
        if matches!(request, Projection::Keys) {
            let mut keys = vec![];
            let mut local = false;
            let mut history = false;
            for (name, _) in base.fields() {
                local |= name.as_str() == "$";
                history |= name.as_str() == "$nodes";
                keys.push(Variable::String(name.as_str().into()));
            }
            if self.history.is_some() && !history {
                keys.push(Variable::String("$nodes".into()));
            }
            if !local && dollar().is_some() {
                keys.push(Variable::String("$".into()));
            }
            return Some(Variable::from_array(keys));
        }
        let value = base.materialize().depth_clone(1);
        if self.history.is_some() {
            value.dot_insert("$nodes", nodes()?);
        }
        if let Some(v) = dollar() {
            value.dot_insert("$", v.materialize());
        }
        Some(value)
    }
}

impl Context<'_> {
    pub(super) fn scoped<'s>(&'s mut self, view: Option<&'s dyn History>) -> Context<'s> {
        Context {
            evaluation: self.evaluation,
            history: view,
            code: self.code,
            mutable: self.mutable,
            steps: self.steps,
            options: self.options,
            host: self.host,
            children: self.children,
            request: self.request,
            realm: self.realm,
            metrics: self.metrics.as_deref_mut(),
            journal: self.journal.as_deref_mut(),
        }
    }
}
