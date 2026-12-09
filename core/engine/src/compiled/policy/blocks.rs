use crate::policy::blocks::{AssertionIr, ConditionOperator};
use std::fmt::Debug;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub(crate) struct TableSelection {
    pub(crate) used_cells: Vec<(u32, Arc<str>)>,
}

impl TableSelection {
    pub(crate) fn used(used_cells: Vec<(u32, Arc<str>)>) -> Self {
        Self { used_cells }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct MatchSelection {
    pub(crate) matched_arm: Option<Arc<str>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operator {
    And,
    Or,
}

impl Operator {
    pub(crate) fn of(operator: &ConditionOperator) -> Self {
        match operator {
            ConditionOperator::And => Operator::And,
            ConditionOperator::Or => Operator::Or,
        }
    }

    fn apply(self, left: bool, right: bool) -> bool {
        match self {
            Operator::And => left && right,
            Operator::Or => left || right,
        }
    }
}

struct Frame {
    acc: bool,
    started: bool,
    combine: Operator,
}

impl Frame {
    fn close(&self, group: bool) -> bool {
        match self.started {
            true => self.combine.apply(self.acc, group),
            false => group,
        }
    }
}

impl AssertionIr {
    pub(crate) fn fold(&self, results: &[bool]) -> bool {
        if self.conditions.is_empty() {
            return false;
        }

        let mut stack: Vec<Frame> = Vec::new();
        let mut acc = false;
        let mut started = false;
        let mut depth = 0u32;
        let mut combine_next = Operator::And;

        for (condition, &cond_result) in self.conditions.iter().zip(results) {
            while condition.depth > depth {
                stack.push(Frame {
                    acc,
                    started,
                    combine: combine_next,
                });
                acc = false;
                started = false;
                combine_next = Operator::And;
                depth += 1;
            }
            while condition.depth < depth {
                if let Some(frame) = stack.pop() {
                    acc = frame.close(acc);
                    started = true;
                }
                depth -= 1;
            }

            acc = match started {
                true => combine_next.apply(acc, cond_result),
                false => cond_result,
            };
            started = true;
            combine_next = Operator::of(&condition.operator);
        }

        while let Some(frame) = stack.pop() {
            acc = frame.close(acc);
        }

        acc
    }
}
