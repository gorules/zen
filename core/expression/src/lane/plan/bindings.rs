//! Resolve earlier outputs to stage indices before register allocation.
//! A prefix can be unrepresentable while a longer path is perfectly valid
//! (e.g. a.b was exported, then a.b is read). Only reject a prefix if it
//! is actually consumed during lowering.
use super::{Exports, Expr, Id, Tree};
use crate::compiler::FetchFastTarget;
use rust_decimal::prelude::ToPrimitive;
use std::sync::Arc;
use zen_types::path::DotPath;

#[derive(Debug)]
pub(in crate::lane) enum Link {
    Output {
        stage: usize,
        fields: Box<[Arc<str>]>,
    },
    Missing,
    Unresolved,
}

impl Tree {
    pub(in crate::lane) fn link(&self, node: Id) -> Option<&Link> {
        self.links
            .binary_search_by_key(&node.slot, |(slot, _)| *slot)
            .ok()
            .map(|i| &self.links[i].1)
    }

    pub(super) fn bind(&mut self, mode: Exports, roots: &[(Box<str>, Id)]) {
        if !matches!(mode, Exports::Named | Exports::Dollar) {
            return;
        }
        let mut previous: Vec<(&str, usize)> = Vec::new();
        let mut start = 0;
        for (stage, (key, root)) in roots.iter().enumerate() {
            let needs_binding = match mode {
                Exports::Named => root.effects.reads_environment(),
                Exports::Dollar => root.effects.reads_dollar(),
                _ => false,
            };
            if !previous.is_empty() && needs_binding {
                for slot in start..=root.slot {
                    if !matches!(
                        self.nodes[slot as usize],
                        Expr::Root | Expr::Identifier(_) | Expr::Member { .. }
                    ) {
                        continue;
                    }
                    let link = if mode == Exports::Named {
                        self.named(slot, &previous)
                    } else {
                        self.dollar(slot, &previous)
                    };
                    if let Some(link) = link {
                        self.links.push((slot, link));
                    }
                }
            }
            start = root.slot + 1;
            if mode == Exports::Named && key.is_empty() {
                continue;
            }
            if let Some((_, index)) = previous.iter_mut().find(|(name, _)| *name == key.as_ref()) {
                *index = stage;
            } else {
                previous.push((key, stage));
            }
        }
    }

    fn named(&self, slot: u32, prior: &[(&str, usize)]) -> Option<Link> {
        let path = self.path(slot, false)?;
        let mut parts = Vec::with_capacity(path.len());
        let mut opaque = false;
        for part in path {
            match part {
                FetchFastTarget::Begin => {}
                FetchFastTarget::String(s) if DotPath::plain(&s) => parts.push(s),
                FetchFastTarget::Root => return Some(Link::Unresolved),
                _ => {
                    opaque = true;
                    break;
                }
            }
        }
        if parts.first().is_some_and(|k| k.starts_with('$')) {
            return Some(Link::Unresolved);
        }
        let key = parts.join(".");
        let &(name, stage) = prior.iter().find(|(k, _)| DotPath::overlaps(k, &key))?;
        if opaque || !DotPath::within(&key, name) {
            return Some(Link::Unresolved);
        }
        Some(Link::Output {
            stage,
            fields: parts[name.split('.').count()..].into(),
        })
    }

    fn dollar(&self, mut slot: u32, prior: &[(&str, usize)]) -> Option<Link> {
        let mut parts = Vec::new();
        while let Expr::Member { node, property } = self.nodes[slot as usize] {
            let Expr::String(p) = &self[property] else {
                return None;
            };
            parts.push(p);
            slot = node.slot;
        }
        if parts.is_empty()
            || !matches!(&self.nodes[slot as usize],Expr::Identifier(v) if v.as_ref()=="$")
        {
            return None;
        }
        parts.reverse();
        let key = parts
            .iter()
            .map(|s| s.as_ref())
            .collect::<Vec<_>>()
            .join(".");
        if let Some(&(name, stage)) = prior
            .iter()
            .filter(|(name, _)| DotPath::within(&key, name))
            .max_by_key(|(name, _)| name.len())
        {
            let fields = parts
                .into_iter()
                .skip(name.split('.').count())
                .cloned()
                .collect();
            return Some(Link::Output { stage, fields });
        }
        Some(
            if prior.iter().any(|(name, _)| DotPath::under(name, &key)) {
                Link::Unresolved
            } else {
                Link::Missing
            },
        )
    }

    pub(in crate::lane) fn member_path(
        &self,
        id: Id,
        dollar_bound: bool,
    ) -> Option<Vec<FetchFastTarget>> {
        self.path(id.slot, dollar_bound)
    }

    pub(super) fn path(&self, mut slot: u32, dollar_bound: bool) -> Option<Vec<FetchFastTarget>> {
        let mut path = Vec::with_capacity(3);
        while let Expr::Member { node, property } = self.nodes[slot as usize] {
            path.push(match &self[property] {
                Expr::String(v) => FetchFastTarget::String(v.clone()),
                Expr::Number(v) => FetchFastTarget::Number(v.to_u32()?),
                _ => return None,
            });
            slot = node.slot;
        }
        match &self.nodes[slot as usize] {
            Expr::Root => path.push(FetchFastTarget::Root),
            Expr::Identifier(name) if name.as_ref() == "$" && dollar_bound => return None,
            Expr::Identifier(v) => {
                path.push(FetchFastTarget::String(v.clone()));
                path.push(FetchFastTarget::Begin);
            }
            _ => return None,
        }
        path.reverse();
        Some(path)
    }
}

impl Tree {
    // Visit full static paths before their prefixes. Renaming a prefix
    // first could turn an unrelated read into a read of the same column.
    pub(super) fn connect(
        &mut self,
        start: u32,
        end: u32,
        stage: usize,
        inputs: &super::super::region::Environment,
    ) -> Result<(), crate::compiler::CompilerError> {
        use super::super::Wire;
        for slot in (start..=end).rev() {
            if !matches!(
                self.nodes[slot as usize],
                Expr::Identifier(_) | Expr::Member { .. }
            ) {
                continue;
            }
            let Some(path) = self.path(slot, false) else {
                continue;
            };
            let mut name = String::new();
            for part in &path {
                match part {
                    FetchFastTarget::Begin => (),
                    FetchFastTarget::String(s) if DotPath::plain(s) => {
                        if !name.is_empty() {
                            name.push('.');
                        }
                        name.push_str(s);
                    }
                    _ => {
                        name.clear();
                        break;
                    }
                }
            }
            let Some((_, source)) = inputs.iter().find(|(key, _)| key.as_ref() == name) else {
                continue;
            };
            let target = match source {
                Wire::Column(key) => {
                    self.nodes[slot as usize] = Expr::Identifier(key.clone());
                    continue;
                }
                Wire::Missing => Link::Missing,
                Wire::Stage(index) if *index < stage => Link::Output {
                    stage: *index,
                    fields: Box::default(),
                },
                Wire::Stage(_) => return Err(crate::compiler::CompilerError::UnexpectedErrorNode),
            };
            self.links.push((slot, target));
        }
        Ok(())
    }
}

#[cfg(test)]
mod root_tests {
    use crate::context::EvaluationContext;
    use crate::lane::{Column, Columns, LaneProgram, LaneRunner, Op, Values};
    use crate::{Scope, Variable};
    use serde_json::json;

    #[test]
    fn root_sites_require_an_explicit_record_binding_and_keep_their_row_operation() {
        let original = LaneProgram::standard("$root.x").unwrap();
        assert!(original.effects(0).unwrap().reads_root());
        assert!(!original.effects(0).unwrap().reads_root_scope());
        assert_eq!(original.program().read_sites().collect::<Vec<_>>(), [None]);
        let mut object = Scope::new(json!({"x":1}).into());
        object.set_local("x".into(), json!(8).into());
        let mut scalar = Scope::new(json!(10).into());
        scalar.set_local("x".into(), json!(9).into());
        let scopes = [object, scalar];
        let columns = Columns::new(2).column("x", Column::new(Values::I64(&[100, 200])));
        let context = EvaluationContext::default();
        let mut runner = LaneRunner::new();
        let mut actual = Vec::new();
        runner.evaluate_bound(
            &original,
            &context,
            &scopes,
            &columns,
            &|_| panic!("a standalone root must not bind an environment column"),
            None,
            |_, result| actual.push(result.unwrap()[0].to_value()),
        );
        assert_eq!(actual, [json!(8), json!(null)]);
        let bound = original
            .with_record_roots()
            .specialize_columns(&columns)
            .unwrap();
        assert!(bound.program().record_roots());
        assert_eq!(bound.program().reads().collect::<Vec<_>>(), ["x"]);
        assert!(bound.path().is_none());
        for (scope, expected) in scopes.iter().zip(actual) {
            assert_eq!(
                runner
                    .evaluate_one(&bound, &context, scope)
                    .unwrap()
                    .to_value(),
                expected
            );
        }
        let mixed = LaneProgram::standard("$root.x == 1 or x == 9")
            .unwrap()
            .with_record_roots();
        assert!(mixed.program().record_roots());
        assert_eq!(
            runner
                .evaluate_one(&mixed, &context, &scopes[1])
                .unwrap()
                .to_value(),
            true
        );
    }

    #[test]
    fn graph_writes_detach_only_the_selected_entries_in_all_bindings() {
        let rows = [("a", "record"), ("b", "$.a"), ("c", "record ?? '$'")];
        let linked = LaneProgram::compile_writes(&rows, &[1, 2, 3]).unwrap();
        let dynamic = LaneProgram::compile_writes(
            &[("a", "record"), ("b", "$[key]"), ("c", "$root.record")],
            &[1, 2, 3],
        )
        .unwrap();
        assert!(!linked.program().chain && dynamic.program().chain);
        for p in [linked, dynamic] {
            let input: Variable = json!({"record":{"n":1},"key":"a"}).into();
            let scopes = [Scope::new(input.clone())];
            for plan in [p.clone(), p.specialize(&scopes).unwrap()] {
                assert!(!plan.detached_output(0));
                assert!(plan.detached_output(1) && plan.detached_output(2));
                LaneRunner::new().evaluate_many(
                    &plan,
                    &EvaluationContext::default(),
                    &scopes,
                    None,
                    |_, values| {
                        let values = values.unwrap().unwrap();
                        values[1].dot_insert("n", json!(2).into());
                        values[2].dot_insert("n", json!(3).into());
                        assert_eq!(values[0].to_value()["n"], 1);
                        assert_eq!(values[1].to_value()["n"], 2);
                        assert_eq!(values[2].to_value()["n"], 3);
                        assert_eq!(input.to_value()["record"]["n"], 1);
                    },
                );
            }
        }
    }

    #[test]
    fn only_unambiguous_immutable_root_members_are_bound() {
        for source in [
            "$root",
            "$root[key]",
            "$root['x.y']",
            "$root['$']",
            "$root['#0']",
            "$root['$nodes'].input",
            "[$root.x, keys($root)]",
            "x = 1; $root.x",
            "v = row; v.n = 7; $root.row.n",
            "map(items, (x = #; $root.x))",
        ] {
            let p = LaneProgram::standard(source).unwrap().with_record_roots();
            assert!(!p.program().record_roots(), "{source}");
        }
        let chained = |next| {
            LaneProgram::compile_many(&[("x", "$root.account.x"), ("y", next)], true)
                .unwrap()
                .with_record_roots()
        };
        for next in ["keys($root)", "$.x", "$root['$'].x"] {
            let p = chained(next);
            assert!(p.program().chain && !p.program().record_roots());
        }
        let p = chained("len($root.items)");
        assert!(!p.program().chain && p.program().record_roots());
        assert_eq!(
            p.program().reads().collect::<Vec<_>>(),
            ["account.x", "items"]
        );
        assert!(p.detached_output(0) && p.detached_output(1));
        assert_eq!(
            p.program()
                .steps
                .iter()
                .filter(|s| matches!(s.op, Op::Snapshot { .. }))
                .count(),
            2
        );
        let input: Variable = json!({"account":{"x":{"n":2}},"items":[4]}).into();
        LaneRunner::new().evaluate_many(
            &p,
            &EvaluationContext::default(),
            &[Scope::new(input.clone())],
            None,
            |_, result| {
                let values = result.unwrap().unwrap();
                assert_eq!(values[1].to_value(), 1);
                values[0].dot_insert("n", json!(42).into());
                assert_eq!(input.to_value()["account"]["x"]["n"], 2);
            },
        );
        let lists = LaneProgram::compile_many(&[("xs", "map($root.items, #)")], true)
            .unwrap()
            .with_record_roots();
        assert!(lists.detached_output(0));
        let input: Variable = json!({"items":[{"n":2}]}).into();
        LaneRunner::new().evaluate_many(
            &lists,
            &EvaluationContext::default(),
            &[Scope::new(input.clone())],
            None,
            |_, result| {
                let values = result.unwrap().unwrap();
                let Variable::Array(list) = &values[0] else {
                    panic!("expected list")
                };
                list.borrow()[0].dot_insert("n", json!(42).into());
                assert_eq!(input.to_value()["items"][0]["n"], 2);
            },
        );
    }
}
