//! Adapt inputs at the boundary. A field's validity denotes presence, even
//! when the field stores an explicit null. Keep the original rows for schema
//! checks, opaque values and observation without reconstructing them eagerly.
use super::shred::{Shelved, Shredder};
use std::rc::Rc;
use std::sync::{Arc, RwLock};
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;
use zen_expression::Variable;

#[derive(Clone, Copy)]
pub(super) struct Input<'a, 'c, 's> {
    pub columns: &'c Columns<'a>,
    pub originals: Option<&'s [Variable]>,
    pub shelved: Option<&'s Shelved>,
    // Carries the logical row mapping, including nested selections.
    pub context: &'s EvaluationContext,
}

impl<'a, 'c, 's> Input<'a, 'c, 's> {
    pub fn native(columns: &'c Columns<'a>, context: &'s EvaluationContext) -> Self {
        Self {
            columns,
            context,
            originals: None,
            shelved: None,
        }
    }

    pub fn rows(
        columns: &'c Columns<'a>,
        originals: &'s [Variable],
        shelved: &'s Shelved,
        context: &'s EvaluationContext,
    ) -> Self {
        debug_assert_eq!(columns.rows, originals.len());
        Self {
            columns,
            originals: Some(originals),
            shelved: Some(shelved),
            context,
        }
    }

    pub fn row(&self, row: usize) -> Variable {
        match self.originals {
            Some(rows) => rows[row].clone(),
            None => self.columns.row(row),
        }
    }
}

/// Local positions index the compact columns. The same selection scopes the
/// random streams and scatters results, errors and recordings back to callers.
pub(super) struct Selection {
    pub rows: Rc<[usize]>,
    pub context: EvaluationContext,
}

impl Selection {
    pub fn new(rows: Vec<usize>, context: &EvaluationContext) -> Self {
        let rows: Rc<[usize]> = rows.into();
        Self {
            context: context.picked(rows.clone()),
            rows,
        }
    }
}

#[derive(Default)]
pub(super) struct GraphLayouts(RwLock<Arc<[Arc<str>]>>);

impl GraphLayouts {
    const LIMIT: usize = 512;

    pub fn adapt(&self, inputs: &[Variable]) -> Shelved {
        #[cfg(test)]
        if super::controls::Controls::get().batch_layout {
            return Shredder::rows(inputs);
        }
        let [input] = inputs else {
            return Shredder::rows(inputs);
        };
        let seen = self.0.read().map(|seen| seen.clone()).unwrap_or_default();
        let (shelved, fresh) = Shredder::single(input, &seen);
        if !fresh.is_empty() && seen.len() + fresh.len() <= Self::LIMIT {
            if let Ok(mut guard) = self.0.write() {
                if guard.len() == seen.len() {
                    *guard = seen.iter().chain(&fresh).cloned().collect();
                }
            }
        }
        shelved
    }
}

// A child may be called with unrelated shapes at different sites. Carrying
// absent fields over from a previous call can change its pass-through order
// and the representation of otherwise identical loop iterations.
pub(super) fn nested(inputs: &[Variable]) -> Shelved {
    match inputs {
        [Variable::Null] => Shelved::whole(inputs),
        [input] => Shredder::row(input),
        _ => Shredder::rows(inputs),
    }
}

pub(super) fn policy(inputs: &[Variable]) -> Shelved {
    // A null policy request is an empty record. The multi-row shredder
    // already skips null roots, so it can borrow the original slice.
    match inputs {
        [Variable::Null] => Shredder::row(&Variable::empty_object()),
        [input] => Shredder::row(input),
        _ => Shredder::layered(inputs),
    }
}

// A path plus a descendant cannot be projected independently. Check all
// prefixes (e.g. "a", "a-b", "a.c" need not be adjacent when sorted).
pub(super) fn clashing(columns: &Columns<'_>) -> bool {
    let mut paths: Vec<&str> = columns.iter().map(|(path, _)| *path).collect();
    if paths.len() > 1 && paths.iter().any(|path| path.is_empty()) {
        return true;
    }
    paths.sort_unstable();
    paths.windows(2).any(|pair| pair[0] == pair[1])
        || paths.iter().any(|path| {
            path.match_indices('.')
                .any(|(end, _)| paths.binary_search(&&path[..end]).is_ok())
        })
}
