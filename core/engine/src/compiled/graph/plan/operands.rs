//! Graph operands are immutable after binding. A register identifies a value,
//! never a producer's position in the instruction stream. In particular,
//! reordering or inlining a call cannot invalidate its other consumers.
use super::run::tape::Block;
use super::{
    Catalog, ChildOp, EachChild, Invoke, JoinMode, LaneOp, Level, Literal, Node, NodeIndex, Ref,
    RowsOp, SlotId, TableOp, M,
};
use crate::compiled::vm::Inst;
use std::sync::Arc;

pub(super) struct Select {
    pub a: Ref,
    pub b: Ref,
    pub take: M,
    pub out: SlotId,
}

pub(super) struct Settle {
    pub item_patch: bool,
    pub a: Ref,
    pub b: Ref,
    pub take: M,
    pub rows: M,
    pub out: SlotId,
}

pub(super) struct Order {
    pub width: usize,
    pub entries: Vec<(usize, M)>,
    pub ranks: Arc<[(usize, M)]>,
}

pub(super) struct Pack {
    pub node: Node,
    pub out: SlotId,
}

pub(super) struct Extract {
    pub from: Ref,
    pub path: Vec<Arc<str>>,
    pub out: SlotId,
}

pub(super) struct Null {
    pub out: SlotId,
}

pub(super) struct Empty {
    pub out: SlotId,
    pub present: M,
}

pub(super) struct Coalesce {
    pub from: Ref,
    pub value: Literal,
    pub out: SlotId,
}

pub(super) struct Merge {
    pub a: Node,
    pub b: Node,
    pub parts: [M; 3],
    pub present: M,
    pub level: Level,
    pub out: SlotId,
}

pub(super) struct Equal {
    pub a: Node,
    pub b: Node,
    pub rows: M,
    pub nulls: Vec<[Ref; 2]>,
    pub out: M,
}

pub(super) struct Join {
    pub inputs: Vec<Ref>,
    pub out: SlotId,
    pub mode: JoinMode,
}

pub(super) struct Map {
    pub node: NodeIndex,
    pub list: Ref,
    pub out: SlotId,
    pub nodes: Option<Vec<(Arc<str>, Ref)>>,
}

pub(super) struct Fail {
    pub node: NodeIndex,
    pub message: Arc<str>,
}

pub(super) trait Operand {
    fn encode(self, pool: &mut Pool) -> Inst;
}

// One source of truth for each instruction's operand type and pool.
// A failed projection transaction pops operands in reverse emission order.
// Predicates and linked expression bodies are attached after this phase.
macro_rules! operands {
    ($($field:ident : $ty:ty => $op:ident),* $(,)?) => {
        #[derive(Default)]
        pub(super) struct Pool {
            $(pub $field: Vec<$ty>,)*
            pub predicate: Vec<LaneOp>,
            pub fused: Vec<Block>,
        }

        $(impl Operand for $ty {
            fn encode(self, pool: &mut Pool) -> Inst {
                let id = u32::try_from(pool.$field.len()).expect("graph operand index");
                pool.$field.push(self);
                Inst::$op(id)
            }
        })*

        impl Catalog {
            pub(super) fn emit(&mut self, operand: impl Operand) {
                self.ops.push(operand.encode(&mut self.pool));
            }

            pub(super) fn rewind(&mut self, start: usize) {
                for instruction in self.ops.drain(start..).rev() {
                    match instruction {
                        $(Inst::$op(index) => {
                            self.pool.$field.pop();
                            debug_assert_eq!(self.pool.$field.len(), index as usize);
                        })*
                        Inst::Enter(_) | Inst::Leave(_) => {}
                        _ => unreachable!("only graph operands are transactional"),
                    }
                }
            }
        }

        impl Pool {
            pub fn bytes(&self) -> usize {
                std::mem::size_of::<Self>()
                    $(+ self.$field.capacity() * std::mem::size_of::<$ty>())*
                    + self.predicate.capacity() * std::mem::size_of::<LaneOp>()
                    + self.fused.capacity() * std::mem::size_of::<Block>()
            }
        }
    };
}

operands! {
    compute: LaneOp => Compute,
    lookup: TableOp => Lookup,
    select: Select => Select,
    settle: Settle => Settle,
    order: Order => Order,
    detach: SlotId => Detach,
    pack: Pack => Pack,
    extract: Extract => Extract,
    null: Null => Null,
    empty: Empty => Empty,
    coalesce: Coalesce => Coalesce,
    merge: Merge => Merge,
    equal: Equal => Equal,
    host: RowsOp => Host,
    invoke: Invoke => Invoke,
    join: Join => Join,
    map: Map => Map,
    fail: Fail => Fail,
    call: ChildOp => Call,
    map_call: EachChild => MapCall,
}

impl Pool {
    pub fn opaque(&self) -> bool {
        !self.host.is_empty()
            || !self.invoke.is_empty()
            || !self.call.is_empty()
            || !self.map_call.is_empty()
    }

    pub fn structural(&self) -> bool {
        !self.merge.is_empty() || !self.equal.is_empty() || !self.join.is_empty()
    }
}
