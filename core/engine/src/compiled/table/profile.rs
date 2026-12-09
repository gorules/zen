use crate::policy::blocks::DecisionTableIr;
use ahash::HashMap;
use std::sync::Arc;
use zen_types::decision::{DecisionTableContent, DecisionTableHitPolicy};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Resolve {
    Row,
    Column,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Rows {
    Objects,
    Fields,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Empty {
    Absent,
    Fill,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Errors {
    Lenient,
    Strict,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Profile {
    pub resolve: Resolve,
    pub rows: Rows,
    pub empty: Empty,
    pub errors: Errors,
    pub trim: bool,
}

impl Profile {
    pub const GRAPH: Profile = Profile {
        resolve: Resolve::Row,
        rows: Rows::Objects,
        empty: Empty::Absent,
        errors: Errors::Lenient,
        trim: true,
    };

    pub const POLICY: Profile = Profile {
        resolve: Resolve::Column,
        rows: Rows::Fields,
        empty: Empty::Fill,
        errors: Errors::Strict,
        trim: true,
    };

    pub fn strict(&self) -> bool {
        self.errors == Errors::Strict
    }
}

type Rule = HashMap<Arc<str>, Arc<str>>;

pub(crate) struct InputIr<'t> {
    pub id: &'t Arc<str>,
    pub field: Option<&'t str>,
}

pub(crate) struct OutputIr<'t> {
    pub id: &'t Arc<str>,
    pub path: &'t str,
    pub collect: bool,
}

pub(crate) struct TableIr<'t> {
    pub profile: Profile,
    pub collect: bool,
    pub inputs: Vec<InputIr<'t>>,
    pub outputs: Vec<OutputIr<'t>>,
    pub rules: Vec<&'t Rule>,
}

impl<'t> TableIr<'t> {
    const FILLED: usize = 64;

    pub fn graph(content: &'t DecisionTableContent) -> Self {
        let mut inputs: Vec<InputIr<'t>> = Vec::with_capacity(content.inputs.len());
        for input in content.inputs.iter() {
            let field = match input.field.as_deref() {
                Some(field) if field.trim() == "$" => {
                    Self::previous(content, &inputs, &input.id).or(Some(field))
                }
                field => field,
            };
            inputs.push(InputIr {
                id: &input.id,
                field,
            });
        }
        Self {
            profile: Profile::GRAPH,
            collect: matches!(content.hit_policy, DecisionTableHitPolicy::Collect),
            inputs,
            outputs: content
                .outputs
                .iter()
                .map(|output| {
                    let (path, collect) = output.write_path();
                    OutputIr {
                        id: &output.id,
                        path,
                        collect,
                    }
                })
                .collect(),
            rules: content.rules.iter().collect(),
        }
    }

    fn previous(
        content: &'t DecisionTableContent,
        before: &[InputIr<'t>],
        id: &Arc<str>,
    ) -> Option<&'t str> {
        let earlier = before
            .iter()
            .rev()
            .find(|input| input.field.is_some_and(|f| !f.trim().is_empty()))?;
        let field = earlier.field?;
        if field.trim() == "$" || field.contains("rand") {
            return None;
        }
        let filled = |rule: &Rule, id: &Arc<str>| rule.get(id).is_some_and(|cell| !cell.is_empty());
        content
            .rules
            .iter()
            .all(|rule| !filled(rule, id) || filled(rule, earlier.id))
            .then_some(field)
    }

    pub fn policy(ir: &'t DecisionTableIr) -> Self {
        Self {
            profile: Profile::POLICY,
            collect: ir.outputs.iter().any(|o| !o.field.is_empty())
                && ir
                    .outputs
                    .iter()
                    .filter(|o| !o.field.is_empty())
                    .all(|o| o.collect),
            inputs: ir
                .inputs
                .iter()
                .map(|input| InputIr {
                    id: &input.id,
                    field: input.field.as_deref(),
                })
                .collect(),
            outputs: ir
                .outputs
                .iter()
                .map(|o| OutputIr {
                    id: &o.id,
                    path: &o.field,
                    collect: o.collect,
                })
                .collect(),
            rules: ir.rules.iter().collect(),
        }
    }

    pub fn cell(&self, rule: &'t Rule, id: &str) -> Option<&'t str> {
        rule.get(id)
            .map(Arc::as_ref)
            .filter(|cell| !cell.is_empty())
    }

    pub fn cells(&self, id: &str) -> Vec<Option<&'t str>> {
        self.rules.iter().map(|rule| self.cell(rule, id)).collect()
    }

    pub fn used(&self, id: &str) -> bool {
        self.rules.iter().any(|rule| self.cell(rule, id).is_some())
    }

    pub fn written(&self) -> impl Iterator<Item = &OutputIr<'t>> {
        self.outputs.iter().filter(|o| !o.path.is_empty())
    }

    pub fn filled(&self) -> bool {
        self.scalar()
            && self.written().all(|o| {
                self.rules
                    .iter()
                    .all(|rule| self.cell(rule, o.id).is_some())
            })
    }

    pub fn scalar(&self) -> bool {
        self.rules.len() <= Self::FILLED
            && self.written().next().is_some()
            && self.written().all(|o| !o.collect)
            && self.inputs.iter().all(|input| {
                input.field.is_some_and(|f| !f.trim().is_empty()) || !self.used(input.id)
            })
    }
}
