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
