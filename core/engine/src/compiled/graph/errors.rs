use crate::compiled::host::NodeError;
use crate::EvaluationError;
use ahash::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use zen_types::decision::DecisionNode;

pub(crate) struct RowErrors<E> {
    rows: usize,
    errors: Vec<Option<E>>,
    failed: usize,
}

impl<E> RowErrors<E> {
    pub fn new(rows: usize) -> Self {
        Self {
            rows,
            errors: Vec::new(),
            failed: 0,
        }
    }

    pub fn ok(&self, row: usize) -> bool {
        row < self.rows && self.get(row).is_none()
    }

    pub fn get(&self, row: usize) -> Option<&E> {
        self.errors.get(row)?.as_ref()
    }

    pub fn generation(&self) -> usize {
        self.failed
    }

    pub fn set(&mut self, row: usize, error: E) {
        if row >= self.rows {
            return;
        }
        // Nested calls generally finish without failures, and only export
        // individual faults. Allocate a dense error column on first use.
        if self.errors.is_empty() {
            self.errors.resize_with(self.rows, || None);
        }
        if let Some(slot) = self.errors.get_mut(row) {
            if slot.is_none() {
                self.failed += 1;
            }
            *slot = Some(error);
        }
    }

    pub fn take(&mut self) -> Vec<Option<E>> {
        self.failed = 0;
        let rows = std::mem::take(&mut self.rows);
        self.errors.resize_with(rows, || None);
        std::mem::take(&mut self.errors)
    }

    pub fn alive(&self, positions: Option<Rc<[usize]>>, seen: &mut usize) -> Option<Rc<[usize]>> {
        if self.failed == *seen {
            return positions;
        }
        *seen = self.failed;
        // A failure removes the row from subsequent instructions, even
        // when the active batch is almost dense. A later call may write
        // through an alias, draw a value or invoke an external function.
        let kept = match &positions {
            Some(rows) => {
                let Some(first) = rows.iter().position(|&row| !self.ok(row)) else {
                    return positions;
                };
                let mut kept = Vec::with_capacity(rows.len() - 1);
                kept.extend_from_slice(&rows[..first]);
                kept.extend(
                    rows[first + 1..]
                        .iter()
                        .copied()
                        .filter(|&row| self.ok(row)),
                );
                kept
            }
            None => {
                let mut kept = Vec::with_capacity(self.rows - self.failed);
                kept.extend((0..self.rows).filter(|&row| self.ok(row)));
                kept
            }
        };
        Some(kept.into())
    }
}

struct Failure(Rc<str>);

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::fmt::Debug for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::error::Error for Failure {}

struct Known {
    node: Arc<str>,
    message: Rc<str>,
    error: Rc<EvaluationError>,
}

pub(crate) struct SharedErrors {
    rows: RowErrors<Rc<EvaluationError>>,
    known: HashMap<(Arc<str>, Rc<str>), Rc<EvaluationError>>,
    last: Option<Known>,
}

impl std::ops::Deref for SharedErrors {
    type Target = RowErrors<Rc<EvaluationError>>;

    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

impl std::ops::DerefMut for SharedErrors {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.rows
    }
}

impl SharedErrors {
    pub fn new(rows: usize) -> Self {
        Self {
            rows: RowErrors::new(rows),
            known: HashMap::default(),
            last: None,
        }
    }

    pub fn fail(&mut self, row: usize, node: &DecisionNode, message: Rc<str>) {
        if !self.ok(row) {
            return;
        }
        if let Some(last) = &self.last {
            if Arc::ptr_eq(&last.node, &node.id) && Rc::ptr_eq(&last.message, &message) {
                let error = last.error.clone();
                self.rows.set(row, error);
                return;
            }
        }
        let error = self
            .known
            .entry((node.id.clone(), message.clone()))
            .or_insert_with(|| {
                Rc::new(NodeError::failure(NodeError::new(
                    node.id.clone(),
                    Failure(message.clone()),
                )))
            })
            .clone();
        self.last = Some(Known {
            node: node.id.clone(),
            message,
            error: error.clone(),
        });
        self.rows.set(row, error);
    }

    pub fn fault(&mut self, row: usize, error: NodeError) {
        if self.ok(row) {
            self.rows.set(
                row,
                Rc::new(NodeError::new(error.node_id, error.source).failure()),
            );
        }
    }

    pub fn share(&mut self, row: usize, error: &Rc<EvaluationError>) {
        if self.ok(row) {
            self.rows.set(row, error.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_fault_retires_only_its_row_before_the_next_call() {
        let mut errors = RowErrors::new(1024);
        let mut seen = 0;
        errors.set(31, ());
        let live = errors.alive(None, &mut seen).unwrap();
        assert_eq!(live.len(), 1023);
        assert_eq!(live[31], 32);

        let mut seen = 0;
        let subset: Rc<[usize]> = (20..70).collect();
        let subset = errors.alive(Some(subset), &mut seen).unwrap();
        assert_eq!(subset.len(), 49);
        assert_eq!(subset[11], 32);
        errors.set(90, ());
        let next = errors.alive(Some(subset.clone()), &mut seen).unwrap();
        assert!(Rc::ptr_eq(&next, &subset));
    }
}
