use super::{Isolation, Write};
use std::sync::{Arc, Mutex, OnceLock};
use zen_expression::{
    lane::{Columns, Kind},
    Variable,
};

#[derive(Clone, Debug)]
pub(crate) struct Schema(pub Arc<[(Write, Kind)]>);
impl Schema {
    fn matches(&self, input: &Columns) -> bool {
        self.0.len() == input.len()
            && self
                .0
                .iter()
                .zip(input.iter())
                .all(|((name, kind), (path, c))| name.key.as_ref() == *path && *kind == c.kind())
    }
    pub fn row(&self, input: &Columns, row: usize, sites: Option<&[usize]>) -> Variable {
        self.assemble(row, sites, |j| input[j].1)
    }
    pub fn assemble<'a>(
        &self,
        row: usize,
        sites: Option<&[usize]>,
        source: impl Fn(usize) -> zen_expression::lane::Column<'a>,
    ) -> Variable {
        let v = Variable::empty_object();
        let mut isolation = Isolation::default();
        let insert = |j: usize| {
            let col = source(j).resolved();
            let value = col.variable(row);
            if col.valid(row) || !matches!(value, Variable::Null) {
                let value = match value {
                    Variable::Object(_) | Variable::Array(_) => isolation.copy(&value),
                    scalar => scalar,
                };
                self.0[j].0.insert(&v, value);
            }
        };
        match sites {
            Some(s) => s.iter().copied().for_each(insert),
            None => (0..self.0.len()).for_each(insert),
        }
        v
    }
    pub(super) fn compile(c: &Columns) -> Self {
        Self(
            c.iter()
                .map(|&(key, c)| (Write::compile(&Arc::from(key)), c.kind()))
                .collect(),
        )
    }
}

/// Layout metadata never owns a batch. The common layout needs no mutex.
pub(crate) struct Bindings<T> {
    first: OnceLock<(Schema, T)>,
    others: Mutex<Vec<(Schema, T)>>,
}
impl<T> Default for Bindings<T> {
    fn default() -> Self {
        Self {
            first: OnceLock::new(),
            others: Mutex::default(),
        }
    }
}
impl<T: Clone> Bindings<T> {
    pub fn bind(&self, input: &Columns, resolve: impl Fn(&Schema) -> T) -> T {
        let compile = || {
            let schema = Schema::compile(input);
            let bound = resolve(&schema);
            (schema, bound)
        };
        let (schema, first) = self.first.get_or_init(compile);
        if schema.matches(input) {
            return first.clone();
        }
        let mut cache = self.others.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, t)) = cache.iter().find(|(s, _)| s.matches(input)) {
            return t.clone();
        }
        let (schema, t) = compile();
        if cache.len() == 7 {
            cache.remove(0);
        }
        cache.push((schema, t.clone()));
        t
    }
}
