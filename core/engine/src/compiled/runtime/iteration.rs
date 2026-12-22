use crate::compiled::program::Iteration;
use zen_expression::{context::EvaluationContext, Variable};

pub(crate) struct Instance {
    pub row: usize,
    pub index: usize,
    pub value: Variable,
    pub single: bool,
}
pub(crate) struct Instances {
    pub items: Vec<Instance>,
    iteration: Iteration,
}
impl Instances {
    pub fn new(n: usize, iteration: Iteration) -> Self {
        Self {
            items: Vec::with_capacity(n),
            iteration,
        }
    }
    pub fn push(&mut self, row: usize, value: &Variable, allow_object: bool) -> bool {
        if self.iteration == Iteration::Once || (allow_object && value.is_object()) {
            self.items.push(Instance {
                row,
                index: 0,
                value: value.clone(),
                single: true,
            });
        } else if let Some(array) = value.as_array() {
            self.items.extend(
                array
                    .borrow()
                    .iter()
                    .enumerate()
                    .map(|(index, v)| Instance {
                        row,
                        index,
                        value: v.clone(),
                        single: false,
                    }),
            );
        } else {
            return false;
        }
        true
    }
    pub fn context(&self, cx: &EvaluationContext, n: usize) -> EvaluationContext {
        if self.iteration != Iteration::Once {
            return cx.items(
                &self
                    .items
                    .iter()
                    .map(|i| (i.row, i.index))
                    .collect::<Vec<_>>(),
            );
        }
        if self.items.len() == n {
            cx.clone()
        } else {
            cx.rows(&self.items.iter().map(|i| i.row).collect::<Vec<_>>())
        }
    }
}

/// Only non-identity parents need a new offset vector. Values stay in their source arrays.
pub(super) struct Groups<'a> {
    pub offsets: std::borrow::Cow<'a, [i32]>,
    pub indices: Option<Vec<usize>>,
}
impl<'a> Groups<'a> {
    pub fn new(offsets: &'a [i32], parents: crate::compiled::Selection) -> Option<Self> {
        if matches!(parents,crate::compiled::Selection::All(n) if n+1==offsets.len()) {
            return Some(Self {
                offsets: offsets.into(),
                indices: None,
            });
        }
        let mut ends = Vec::with_capacity(parents.len() + 1);
        let mut items = Vec::new();
        ends.push(0);
        for i in parents {
            items.extend(offsets[i] as usize..offsets[i + 1] as usize);
            ends.push(i32::try_from(items.len()).ok()?);
        }
        Some(Self {
            offsets: ends.into(),
            indices: Some(items),
        })
    }
}
