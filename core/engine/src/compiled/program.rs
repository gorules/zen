use super::{
    access::{Projection, Versions, Write},
    compiler::{Expr, Fault},
};
use std::{
    ops::{Index, IndexMut},
    sync::Arc,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub(crate) struct Id(pub usize);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Slot(pub usize);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FieldId(pub usize);
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ProgramId(pub Arc<str>);
impl AsRef<str> for ProgramId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

pub(crate) struct Program<B> {
    pub steps: Vec<Step<B>>,
    pub inputs: super::access::Bindings<super::access::Schema>,
}
pub(crate) struct Step<B> {
    pub binding: B,
    pub op: Instruction,
    pub access: Versions,
    pub label: u64,
}
impl<B> Index<Id> for Program<B> {
    type Output = Step<B>;
    fn index(&self, i: Id) -> &Self::Output {
        &self.steps[i.0]
    }
}
impl<B> IndexMut<Id> for Program<B> {
    fn index_mut(&mut self, i: Id) -> &mut Self::Output {
        &mut self.steps[i.0]
    }
}
impl<B> Program<B> {
    pub fn schedule(&mut self, order: &[Id]) {
        let mut last = vec![None; self.steps.len()];
        for &id in order {
            for &input in &self[id].access.inputs {
                last[input.0] = Some(id)
            }
        }
        for (i, reader) in last.into_iter().enumerate() {
            let source = Id(i);
            if let Some(id) =
                reader.filter(|_| self[source].access.lifetime != super::access::Lifetime::Retained)
            {
                self[id].access.release.push(source);
            }
        }
    }
}

pub(crate) enum Instruction {
    Bind(Port),
    Assign(Assignment),
    Switch(Switch),
    Call(ProgramId),
    Assert(Assertion),
    Host(HostCall),
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Port {
    Input,
    Output,
}
pub(crate) use super::runtime::host::HostCall;
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Iteration {
    #[default]
    Once,
    Each,
    Ordered,
}

pub(crate) struct Assignment {
    pub fields: Vec<Field>,
    pub projection: Result<Projection, Fault>,
    pub assembled: bool,
    pub repeated: bool,
}
pub(crate) struct Field {
    pub id: Arc<str>,
    pub path: Write,
    pub value: Arc<str>,
    pub history: bool,
}
pub(crate) struct Assertion {
    pub path: Write,
    pub conditions: Vec<Condition>,
}
pub(crate) struct Condition {
    pub test: Expr,
    pub depth: u32,
    pub op: Operator,
}
#[derive(Clone, Copy)]
pub(crate) enum Operator {
    And,
    Or,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dispatch {
    Route { first: bool },
    Object { all: bool },
    First,
    PerField,
}
pub(crate) struct Switch {
    pub mode: Dispatch,
    pub index: Vec<(FieldId, crate::nodes::decision_table::index::ColumnIndex)>,
    pub slots: Vec<Slot>,
    pub fields: Vec<Option<Expr>>,
    pub columns: Vec<Target>,
    pub rules: Vec<Rule>,
    pub collect: bool,
}
pub(crate) struct Target {
    pub id: Arc<str>,
    pub path: Write,
    pub list: Option<Slot>,
}
pub(crate) type Routes = smallvec::SmallVec<[usize; 1]>;
pub(crate) struct Rule {
    pub id: Option<Arc<str>>,
    pub tests: Vec<(FieldId, Expr)>,
    pub writes: Vec<(FieldId, Expr)>,
}
impl Switch {
    pub fn history(&self) -> bool {
        self.fields.iter().flatten().any(|e| e.history)
            || self
                .rules
                .iter()
                .any(|r| r.tests.iter().chain(&r.writes).any(|(_, e)| e.history))
    }
}
