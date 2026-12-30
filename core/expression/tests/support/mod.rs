#![allow(dead_code)]
use zen_expression::lane::{Names, Program, Slot, Slots, Step};
use zen_expression::ExpressionKind;

/// Compiles expressions which read their names below one slot.
pub struct Place<'s>(pub &'s mut Slots, pub Slot);
impl Place<'_> {
    pub fn compile(&mut self, source: &str, kind: ExpressionKind, steps: bool) -> Program {
        Program::linked(source, kind, steps, self).unwrap()
    }
    pub fn standard(&mut self, source: &str) -> Program {
        self.compile(source, ExpressionKind::Standard, false)
    }
    pub fn unary(&mut self, source: &str) -> Program {
        self.compile(source, ExpressionKind::Unary, false)
    }
}
impl Names for Place<'_> {
    fn root(&self) -> Slot {
        self.1
    }
    fn slot(&mut self, path: &[Step]) -> Slot {
        self.0.below(self.1, path)
    }
}
