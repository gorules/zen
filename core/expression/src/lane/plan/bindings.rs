//! Resolve earlier outputs to stage indices before register allocation.
//! A prefix can be unrepresentable while a longer path is perfectly valid
//! (e.g. a.b was exported, then a.b is read). Only reject a prefix if it
//! is actually consumed during lowering.
use super::{Exports, Expr, Id, Tree};
use crate::compiler::FetchFastTarget;
use crate::lane::region::{Wire, Wires};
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

impl Expr {
    fn wired_column(&self, target: &Arc<str>, fields: &[Arc<str>]) -> Self {
        // A qualified wire can itself be a relocated leaf. There need
        // not be a child to revisit when its new receiver is literal.
        let qualified = target.contains('.') && target.split('.').all(DotPath::plain);
        // A member lookup stays nullable on a non-object scope, even
        // when an exact wire reduces it to a single physical name.
        if !qualified
            && fields.is_empty()
            && matches!(self, Self::Identifier(_) | Self::External(_))
        {
            return Self::External(target.clone());
        }
        let tail = fields.iter().cloned();
        Self::Qualified(if qualified {
            target
                .split('.')
                .map(Arc::<str>::from)
                .chain(tail)
                .collect()
        } else {
            std::iter::once(target.clone()).chain(tail).collect()
        })
    }
}

impl Tree {
    pub(in crate::lane) fn link(&self, node: Id) -> Option<&Link> {
        self.links
            .binary_search_by_key(&node.slot, |(slot, _)| *slot)
            .ok()
            .map(|i| &self.links[i].1)
    }

    pub(super) fn bind(&mut self, mode: Exports, roots: &[(Box<str>, Id)], wires: &Wires<'_>) {
        let mode = mode.bindings();
        if !matches!(mode, Exports::Named | Exports::Dollar) {
            return;
        }
        let mut previous: Vec<(&str, usize)> = Vec::new();
        let mut live = smallvec::SmallVec::<[bool; 64]>::new();
        let mut start = 0;
        for (stage, (key, root)) in roots.iter().enumerate() {
            if mode == Exports::Named
                && root.effects.reads_environment()
                && (!previous.is_empty() || !wires.is_empty())
            {
                // Parents follow their operands in this arena. Resolve the
                // longest original name first. An exact binding consumes
                // its receiver chain, unless another use also needs it.
                let first = self.links.len();
                live.clear();
                live.resize((root.slot - start + 1) as usize, false);
                live[(root.slot - start) as usize] = true;
                for slot in (start..=root.slot).rev() {
                    if !live[(slot - start) as usize] {
                        continue;
                    }
                    if let Some(link) = self.named(slot, &previous, stage, wires) {
                        self.links.push((slot, link));
                        continue;
                    }
                    self.nodes[slot as usize].operands(|id| {
                        live[(id.slot - start) as usize] = true;
                    });
                }
                self.links[first..].reverse();
            } else if mode == Exports::Dollar && !previous.is_empty() && root.effects.reads_dollar()
            {
                for slot in start..=root.slot {
                    if !matches!(self.nodes[slot as usize], Expr::Member { .. }) {
                        continue;
                    }
                    if let Some(link) = self.dollar(slot, &previous) {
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

    fn named(
        &mut self,
        slot: u32,
        prior: &[(&str, usize)],
        stage: usize,
        wires: &Wires<'_>,
    ) -> Option<Link> {
        if !matches!(
            self.nodes[slot as usize],
            Expr::Root
                | Expr::Identifier(_)
                | Expr::External(_)
                | Expr::Qualified(_)
                | Expr::Member { .. }
        ) {
            return None;
        }
        let (path, external) = self.path(slot, Exports::None)?;
        let mut parts = Vec::with_capacity(path.len());
        let mut opaque = false;
        for part in path {
            match part {
                FetchFastTarget::Begin => {}
                FetchFastTarget::String(s) if parts.is_empty() || DotPath::plain(&s) => {
                    parts.push(s)
                }
                FetchFastTarget::Root => return (!prior.is_empty()).then_some(Link::Unresolved),
                _ => {
                    opaque = true;
                    break;
                }
            }
        }
        if parts.is_empty() {
            return None;
        }
        // An opaque head is one physical column. Never synthesize a
        // dotted alias from its spelling and a local member label.
        let count = if DotPath::plain(&parts[0]) {
            parts.len()
        } else {
            1
        };
        let key = parts[..count].join(".");
        if !wires.is_empty() {
            // Probe only component boundaries of the original name. Even
            // a shorter explicit wire supersedes an implicit exact match.
            let (mut name, mut cut) = (key.as_str(), count);
            loop {
                if let Some(&wire) = wires.get(&(stage, name)) {
                    if opaque {
                        // Revisit the receiver below the index or quoted
                        // property. Those accesses keep their own semantics.
                        return None;
                    }
                    let fields = &parts[cut..];
                    return match wire {
                        Wire::Column(target) => {
                            let node = &mut self.nodes[slot as usize];
                            *node = node.wired_column(target, fields);
                            None
                        }
                        Wire::Stage(index) => Some(Link::Output {
                            stage: *index,
                            fields: fields.into(),
                        }),
                        Wire::Missing => Some(Link::Missing),
                    };
                }
                if cut == 1 {
                    break;
                }
                name = name.rsplit_once('.')?.0;
                cut -= 1;
            }
        }
        if external || prior.is_empty() {
            return None;
        }
        if parts[0].starts_with('$') {
            return Some(Link::Unresolved);
        }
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
        exports: Exports,
    ) -> Option<Vec<FetchFastTarget>> {
        let (path, _) = self.path(id.slot, exports)?;
        // A region can bind the receiver and read a quoted label with
        // Field. Only members before the first index enter the site key.
        if exports == Exports::Named
            && matches!(path.first(), Some(FetchFastTarget::Begin))
            && matches!(path.get(2), Some(FetchFastTarget::String(_)))
            && path
                .iter()
                .take_while(|p| !matches!(p, FetchFastTarget::Number(_)))
                .any(|p| matches!(p, FetchFastTarget::String(name) if !DotPath::plain(name)))
        {
            return None;
        }
        Some(path)
    }

    // A literal external head is one physical column. Keep the complete
    // member suffix as tokens, including quoted labels. Stop before an
    // index so its original Fetch and numeric coercions remain intact.
    pub(in crate::lane) fn literal_member(&self, id: Id) -> Option<Vec<FetchFastTarget>> {
        let (path, external) = self.path(id.slot, Exports::Named)?;
        (external && crate::lane::program::literal_members(&path).is_some()).then_some(path)
    }

    // A stage or missing value supplies the actual receiver for a longer
    // read. An unresolved parent may still have a valid, disjoint child.
    pub(in crate::lane) fn bound_receiver(&self, node: Id, exports: Exports) -> bool {
        exports == Exports::Named
            && matches!(self.link(node), Some(Link::Output { .. } | Link::Missing))
    }

    fn path(&self, mut slot: u32, exports: Exports) -> Option<(Vec<FetchFastTarget>, bool)> {
        let mut path = Vec::with_capacity(3);
        while let Expr::Member { node, property } = self.nodes[slot as usize] {
            if self.bound_receiver(node, exports) {
                return None;
            }
            path.push(match &self[property] {
                Expr::String(v) => FetchFastTarget::String(v.clone()),
                Expr::Number(v) => FetchFastTarget::Number(v.to_u32()?),
                _ => return None,
            });
            slot = node.slot;
        }
        let head = &self.nodes[slot as usize];
        match head {
            Expr::Root => path.push(FetchFastTarget::Root),
            Expr::Identifier(name) if name.as_ref() == "$" && exports == Exports::Dollar => {
                return None
            }
            Expr::Identifier(v) | Expr::External(v) => {
                path.push(FetchFastTarget::String(v.clone()));
                path.push(FetchFastTarget::Begin);
            }
            Expr::Qualified(parts) => {
                path.extend(parts.iter().rev().cloned().map(FetchFastTarget::String));
                path.push(FetchFastTarget::Begin);
            }
            _ => return None,
        }
        path.reverse();
        Some((path, matches!(head, Expr::External(_) | Expr::Qualified(_))))
    }
}

#[cfg(test)]
mod root_tests {
    use crate::context::EvaluationContext;
    use crate::lane::{Column, Columns, LaneProgram, LaneRunner, Op, Values};
    use crate::{Scope, Variable};
    use serde_json::json;

    #[test]
    fn only_live_winning_wires_contribute_to_stage_lifetimes() {
        use super::super::Input;
        use super::Link;
        use crate::lane::{Region, Term, Wire};

        let mut region = Region::default();
        region.embed("xs", &LaneProgram::standard("seed + 1").unwrap(), 0, vec![]);
        let shorter = region.push(Term::text("seed + 2"), vec![]);
        let actual = region.push(Term::text("items"), vec![]);
        region.push(
            Term::text("xs.values[0]"),
            vec![
                ("xs".into(), Wire::Stage(shorter)),
                ("xs.values".into(), Wire::Stage(actual)),
            ],
        );
        let plan = region.compile(&[false, false, false, true]).unwrap();
        let Input::Entries { tree, .. } = &plan.plan.input else {
            panic!()
        };
        assert!(matches!(
            tree.links.as_slice(),
            [(_, Link::Output { stage: 2, .. })]
        ));
        assert_eq!(tree.retire, vec![vec![0], vec![1], vec![], vec![2]]);
        let root = Scope::new(json!({"seed": 2, "items": [7], "xs": {"values": [93]}}).into());
        let out = LaneRunner::new().evaluate_one(&plan, &EvaluationContext::default(), &root);
        assert_eq!(out.unwrap().to_value(), 7);
    }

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
    fn injected_receivers_require_a_snapshot_on_every_observing_stage() {
        for source in [
            "$nodes.input.items[0].v",
            "active ? $nodes['input'].o : null",
            "map(items, $nodes.input.o)",
            "$nodes[which].o",
        ] {
            let entries = [("rows", "items"), ("prior", source)];
            let writes = LaneProgram::compile_writes(&entries, &[1, 2]).unwrap();
            assert!(writes.snapshots_local("$nodes"), "{source}");
            assert!(!writes.snapshots_local("items"));
            let raw = LaneProgram::compile_many(&entries, false).unwrap();
            assert!(!raw.snapshots_local("$nodes"), "{source}");
        }
        for source in [
            "active ? $nodes['in.put'].o : null",
            "a = $nodes.input.o; a",
            "a = $nodes.input.o; a.v = 7; a",
            "$root[which]",
            "$[which]",
        ] {
            let entries = [("rows", "items"), ("prior", source)];
            let writes = LaneProgram::compile_writes(&entries, &[1, 2]).unwrap();
            assert!(!writes.snapshots_local("$nodes"), "{source}");
        }
        let object =
            LaneProgram::compile_object(&[("old", "$nodes.input.o"), ("old.v", "0")], &[1, 2])
                .unwrap();
        assert!(!object.snapshots_local("$nodes"));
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
            "[$root.x, keys($root), $root]",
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
        for next in [
            "keys($root ?? {})",
            "$root['$'].x",
            "$",
            "$[key]",
            "$['x.y']",
            "tmp = $.x; tmp",
        ] {
            let p = chained(next);
            assert!(p.program().chain && !p.program().record_roots(), "{next}");
        }
        for entries in [
            [("a.b", "$root.x"), ("seen", "$.a")],
            [("a", "$root.x"), ("a.b", "$.a")],
        ] {
            let p = LaneProgram::compile_writes(&entries, &[])
                .unwrap()
                .with_record_roots();
            assert!(p.program().chain && !p.program().record_roots());
        }
        let linked = chained("$.x");
        assert!(linked.program().record_roots() && !linked.program().chain);
        assert_eq!(linked.program().reads().collect::<Vec<_>>(), ["account.x"]);
        assert!(linked.detached_output(0) && linked.detached_output(1));
        let account: Variable = json!({"account":{"x":{"n":1}}}).into();
        LaneRunner::new().evaluate_many(
            &linked,
            &EvaluationContext::default(),
            &[Scope::new(account.clone())],
            None,
            |_, result| {
                let values = result.unwrap().unwrap();
                values[0].dot_insert("n", json!(42).into());
                assert_eq!(values[1].to_value(), json!({"n":1}));
                assert_eq!(account.to_value()["account"]["x"]["n"], 1);
            },
        );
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

    #[test]
    fn root_keys_keep_the_row_chain_for_supplied_locals() {
        let p = LaneProgram::compile_writes(
            &[
                ("before", "keys($root)"),
                ("x", "v * 2"),
                ("after", "keys($root)"),
            ],
            &[],
        )
        .unwrap()
        .with_record_roots();
        assert!(p.program().record_roots() && !p.program().chain);
        assert!(p.effects(2).unwrap().reads_root_scope());
        let mut aliased = Scope::new(json!({"v":1}).into());
        aliased.set_local(Variable::dollar_key(), aliased.base().clone());
        let scopes = [Scope::new(json!({"v":2}).into()), aliased];
        assert!(p.for_rows(&scopes, None, None).chain);
        let stale = [Variable::from(json!({"stale": 1})), Variable::Null];
        let columns = Columns::new(2).column("", Column::new(Values::Any(&stale)));
        LaneRunner::new().evaluate_bound(
            &p,
            &EvaluationContext::default(),
            &scopes,
            &columns,
            &|name| match name {
                "" => crate::lane::Binding::Column(0),
                _ => crate::lane::Binding::Row,
            },
            None,
            |row, result| {
                let values = result.unwrap();
                if row == 0 {
                    assert_eq!(values[0].to_value(), json!(["v"]));
                    assert_eq!(values[2].to_value(), json!(["v", "$"]));
                } else {
                    assert_eq!(values[0].to_value(), json!(["v", "$"]));
                    assert_eq!(values[2].to_value(), json!(["v", "before", "x", "$"]));
                }
            },
        );
        assert_eq!(scopes[1].base().to_value(), json!({"v":1}));
    }

    #[test]
    fn root_chains_guard_supplied_dollars_and_retain_snapshot_edges() {
        let entries = [
            ("a.b", "v"),
            ("copy", "$.a.b"),
            ("fallback", "$.absent ?? $root.v"),
            ("captured", "map([1, 2], $.copy == null ? # : $.copy.n)"),
            ("seen", "$root.a.b.n"),
        ];
        let original = LaneProgram::compile_writes(&entries, &[]).unwrap();
        assert!(original.program().chain && !original.program().record_roots());
        let linked = original.clone().with_record_roots();
        assert!(linked.program().record_roots() && !linked.program().needs_scope());
        assert!(!linked.detached_output(0));
        assert!((1..entries.len()).all(|stage| linked.detached_output(stage)));
        let base: Variable = json!({"v":{"n":7},"a":{"b":{"n":9}},"$":{"absent":99}}).into();
        let local = |dollar| {
            let mut row = Scope::new(base.clone());
            row.set_local(Variable::dollar_key(), dollar);
            row
        };
        let scopes = [
            Scope::new(base.clone()),
            local(json!(false).into()),
            local(json!({"a":false,"absent":13}).into()),
            local(base.clone()),
        ];
        let ctx = EvaluationContext::default();
        for p in [&linked, &linked.specialize(&scopes).unwrap()] {
            let mut runner = LaneRunner::new();
            for mask in [Some(&[true, true, false, false][..]), None] {
                assert_eq!(p.for_rows(&scopes, None, mask).chain, mask.is_none());
                let run = |runner: &mut LaneRunner, plan: &LaneProgram| {
                    let mut values = Vec::new();
                    runner.evaluate_many(plan, &ctx, &scopes, mask, |_, row| {
                        values.push(row.map(|result| {
                            result
                                .unwrap()
                                .iter()
                                .map(Variable::to_value)
                                .collect::<Vec<_>>()
                        }));
                    });
                    values
                };
                let result = run(&mut runner, p);
                assert_eq!(result, run(&mut runner, &original));
                assert_eq!(result[0].as_ref().unwrap()[2], json!({"n":7}));
                if mask.is_none() {
                    assert_eq!(result[2].as_ref().unwrap()[1], json!(null));
                    assert_eq!(result[2].as_ref().unwrap()[2], 13);
                    assert_eq!(result[2].as_ref().unwrap()[3], json!([1, 2]));
                    assert_eq!(result[3].as_ref().unwrap()[4], 7);
                }
            }
        }
        assert_eq!(base.to_value()["a"]["b"]["n"], 9);
    }
}
