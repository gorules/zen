use super::Expr;
use crate::{model::DecisionTableContent, policy::blocks::DecisionTableIr};
use std::sync::Arc;
use zen_expression::ExpressionKind;

pub(crate) struct Table {
    pub index: Option<crate::nodes::decision_table::index::TableIndex>,
    pub slots: Vec<usize>,
    pub fields: Vec<Option<Expr>>,
    pub columns: Vec<Target>,
    pub rules: Vec<Rule>,
    pub collect: bool,
}
pub(crate) struct Target {
    pub id: Arc<str>,
    pub path: Arc<str>,
    pub collect: bool,
}
pub(crate) struct Rule {
    pub id: Option<Arc<str>>,
    pub tests: Vec<(usize, Expr)>,
    pub writes: Vec<(usize, Expr)>,
}
impl Table {
    pub fn graph(id: &str, t: &DecisionTableContent) -> Self {
        let targets = t
            .outputs
            .iter()
            .map(|c| {
                let (path, collect) = c.write_path();
                Target {
                    id: c.id.clone(),
                    path: path.into(),
                    collect,
                }
            })
            .collect();
        Self::compile(id, &t.inputs, targets, &t.rules)
    }
    pub fn policy(id: &str, t: &DecisionTableIr) -> Self {
        let targets = t
            .outputs
            .iter()
            .map(|c| Target {
                id: c.id.clone(),
                path: c.field.clone(),
                collect: c.collect && !c.field.is_empty(),
            })
            .collect();
        let mut rules = t.rules.clone();
        for rule in &mut rules {
            rule.retain(|_, s| !s.trim().is_empty());
        }
        let mut table = Self::compile(id, &t.inputs, targets, &rules);
        table.index = t.table_index().cloned();
        table
    }
    fn compile(
        id: &str,
        inputs: &[zen_types::decision::DecisionTableInputField],
        columns: Vec<Target>,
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
            .collect();
        let fields = inputs
            .iter()
            .map(|c| c.field.as_ref().map(|f| Expr::new(f, &[id, &c.id])))
            .collect();
        let collect = columns.iter().any(|c| c.collect);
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
                        Some((i, Expr::compile(text, &[id, label, &c.id], kind)))
                    })
                    .collect();
                let writes = columns
                    .iter()
                    .enumerate()
                    .filter_map(|(i, c)| {
                        let text = r
                            .get(&c.id)
                            .filter(|x| !x.is_empty() && !c.path.is_empty())?;
                        Some((i, Expr::new(text, &[id, label, &c.id])))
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
            index: None,
            slots,
            fields,
            columns,
            rules,
            collect,
        }
    }
}
