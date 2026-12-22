use super::Expr;
use crate::{model::DecisionTableContent, policy::blocks::DecisionTableIr};
use std::sync::Arc;
use zen_expression::ExpressionKind;

use crate::compiled::{
    access::Write,
    program::{Dispatch, FieldId, Rule, Slot, Switch, Target},
};
impl Switch {
    pub fn branches(mode: Dispatch, columns: Vec<Target>, rules: Vec<Rule>) -> Self {
        Self {
            mode,
            columns,
            rules,
            fields: vec![None],
            slots: vec![Slot(0)],
            index: vec![],
            collect: false,
        }
    }
    pub fn graph(id: &str, t: &DecisionTableContent) -> Self {
        let targets = t
            .outputs
            .iter()
            .map(|c| {
                let (path, collect) = c.write_path();
                Target {
                    id: c.id.clone(),
                    path: Write::compile(&path.into()),
                    list: collect.then_some(Slot(0)),
                }
            })
            .collect();
        let mut branch = Self::compile(id, &t.inputs, targets, &t.rules);
        branch.mode = Dispatch::Object {
            all: t.hit_policy == crate::model::DecisionTableHitPolicy::Collect,
        };
        branch
    }
    pub fn policy(id: &str, t: &DecisionTableIr) -> Self {
        let targets = t
            .outputs
            .iter()
            .map(|c| Target {
                id: c.id.clone(),
                path: Write::compile(&c.field),
                list: (c.collect && !c.field.is_empty()).then_some(Slot(0)),
            })
            .collect();
        let mut rules = t.rules.clone();
        for rule in &mut rules {
            rule.retain(|_, s| !s.trim().is_empty());
        }
        let mut table = Self::compile(id, &t.inputs, targets, &rules);
        if let Some(index) = t.table_index() {
            table.index = index
                .columns
                .iter()
                .enumerate()
                .filter_map(|(i, c)| Some((FieldId(i), c.clone()?)))
                .collect();
        }
        table
    }
    fn compile(
        id: &str,
        inputs: &[zen_types::decision::DecisionTableInputField],
        mut columns: Vec<Target>,
        rules: &[ahash::HashMap<Arc<str>, Arc<str>>],
    ) -> Self {
        let slots = inputs
            .iter()
            .enumerate()
            .map(|(i, f)| {
                inputs[..i]
                    .iter()
                    .position(|x| x.field == f.field)
                    .unwrap_or(i)
            })
            .map(Slot)
            .collect();
        let fields = inputs
            .iter()
            .map(|c| c.field.as_ref().map(|f| Expr::new(f, &[id, &c.id])))
            .collect();
        let collect = columns.iter().any(|c| c.list.is_some());
        for i in 0..columns.len() {
            if columns[i].list.is_some() {
                let j = columns[..i]
                    .iter()
                    .position(|c| c.list.is_some() && c.path.key == columns[i].path.key)
                    .unwrap_or(i);
                columns[i].list = Some(Slot(j));
            }
        }
        let rules = rules
            .iter()
            .enumerate()
            .map(|(n, r)| {
                let key = r.get("_id").cloned();
                let index = n.to_string();
                let label = key.as_deref().unwrap_or(&index);
                let tests = inputs
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let text = r.get(&c.id).filter(|x| !x.is_empty())?;
                        let kind = if c.field.is_some() {
                            ExpressionKind::Unary
                        } else {
                            ExpressionKind::Standard
                        };
                        Some((FieldId(i), Expr::compile(text, &[id, label, &c.id], kind)))
                    })
                    .collect();
                let writes = columns
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let text = r
                            .get(&c.id)
                            .filter(|x| !x.is_empty() && !c.path.is_empty())?;
                        Some((FieldId(i), Expr::new(text, &[id, label, &c.id])))
                    })
                    .collect();
                Rule {
                    id: key,
                    tests,
                    writes,
                }
            })
            .collect();
        Self {
            mode: Dispatch::PerField,
            index: vec![],
            slots,
            fields,
            columns,
            rules,
            collect,
        }
    }
}
