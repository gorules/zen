//! Physical choices for one issue. Lowering supplies neither a transfer
//! permission nor a representation. The linker derives them from access,
//! lifetime and the schedule that will actually execute this issue.
use super::*;

// The enclosing request owns the external handles. A root receiver
// can require a boundary even when every declared write is top-level.
#[derive(Clone, Copy)]
pub(super) enum Intake {
    Read,
    Watch,
    Root,
    Isolate,
}

impl Intake {
    pub fn link(effects: &effects::Effects) -> Self {
        if effects.history || effects.watch && !effects.writes.is_empty() {
            Self::Isolate
        } else if !effects.writes.is_empty() {
            Self::Root
        } else if effects.watch {
            Self::Watch
        } else {
            Self::Read
        }
    }
}

// A partial in-place store must leave the old rows in the frame even
// when this is the last instruction to read that slot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Ownership {
    Share,
    Take,
    Update,
    Partial,
}

impl Ownership {
    pub fn transfers(self) -> bool {
        matches!(self, Self::Take | Self::Update)
    }

    pub fn inplace(self) -> bool {
        matches!(self, Self::Update | Self::Partial)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Input {
    Slot(Slot, Ownership),
    Join(Slot, Ownership),
    Arm(Slot, usize, Ownership),
    Merge,
    Sink(Slot, Ownership),
    Endings,
}

impl Input {
    fn link(a: &Action) -> Self {
        let usage = |id| {
            if a.dst != id {
                Ownership::Share
            } else if a.gate.is_some() {
                Ownership::Partial
            } else {
                Ownership::Update
            }
        };
        match &a.src {
            Source::Slot(id) => Self::Slot(*id, usage(*id)),
            Source::Join(e) if e.len() == 1 => match e[0].arm {
                Some(arm) => Self::Arm(e[0].slot, arm, Ownership::Share),
                None => Self::Join(e[0].slot, usage(e[0].slot)),
            },
            Source::Ending(e) if e.len() == 1 && e[0].arm.is_none() => {
                Self::Sink(e[0].slot, Ownership::Share)
            }
            Source::Ending(_) => Self::Endings,
            Source::Join(_) => Self::Merge,
        }
    }

    // Fallback stages share one outer release list. Only their in-place
    // updates can take the old value before the entire region has issued.
    pub fn retire(&mut self, release: &[Slot]) {
        match self {
            Self::Slot(id, access)
            | Self::Join(id, access)
            | Self::Arm(id, _, access)
            | Self::Sink(id, access)
                if *access == Ownership::Share && release.contains(id) =>
            {
                *access = Ownership::Take;
            }
            _ => {}
        }
    }

    pub fn direct(self) -> (Slot, Ownership) {
        match self {
            Self::Slot(id, access) | Self::Join(id, access) => (id, access),
            _ => unreachable!("direct input required by schedule"),
        }
    }

    pub fn inplace(self) -> bool {
        match self {
            Self::Slot(_, access) | Self::Join(_, access) => access.inplace(),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Memo {
    Once,
    Save,
    Reuse(Slot),
}

impl Memo {
    pub fn source(self) -> Option<Slot> {
        match self {
            Self::Reuse(slot) => Some(slot),
            _ => None,
        }
    }
}

// Selector effects execute here. A scalar child's own writes invalidate
// pending caches here but redirect external handles only inside the child,
// after its masks and gates. Mapped writes use parent coordinates here.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Targets {
    None,
    Fields,
    IncludingHistory,
}

impl Targets {
    pub fn link(paths: &[effects::Target], history: bool) -> Self {
        if history {
            Self::IncludingHistory
        } else if paths.is_empty() {
            Self::None
        } else {
            Self::Fields
        }
    }
}

#[derive(Clone)]
pub(super) enum Protection {
    Read,
    Local(Targets),
    Child { selector: Targets, callee: Targets },
    Members(proof::Member),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Predicates {
    Dense,
    Filter,
    Preselect,
    Demand,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Waves {
    Together,
    Conflicts,
    Ordered,
    ParentStreams,
    ItemStreams,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Partition {
    Whole,
    Lists,
    Members,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Receiver {
    Scoped,
    Candidate,
    Ordered,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Commit {
    Assign,
    Written,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Items {
    Rows,
    Collect { borrow: bool },
    Patch { borrow: bool, classify: bool },
    Named(Receiver, Commit),
}

pub(super) enum History {
    None,
    Snapshot,
    KeyOnly,
    Fields(Box<HistoryFields>),
    Live,
    Inherit,
}

// Snapshot keys belong to the logical graph, their positions to the
// current activation's history layout. Several fields may use one snapshot.
pub(super) struct HistoryFields {
    sources: Box<[Key]>,
    members: Box<[(usize, Key)]>,
    positions: layout::Site<Option<layout::Slots>>,
}

impl HistoryFields {
    fn link(paths: &[Key]) -> History {
        if paths.is_empty() {
            return History::KeyOnly;
        }
        let mut indices = ahash::HashMap::default();
        let mut sources = Vec::new();
        let mut members = Vec::with_capacity(paths.len());
        for path in paths {
            let Some((name, _)) = path.split_once('.') else {
                return History::Snapshot;
            };
            let index = *indices.entry(name).or_insert_with(|| {
                sources.push(Key::from(name));
                sources.len() - 1
            });
            members.push((index, path.clone()));
        }
        History::Fields(Box::new(Self {
            sources: sources.into_boxed_slice(),
            members: members.into_boxed_slice(),
            positions: Default::default(),
        }))
    }

    pub fn project<'a>(&self, data: &Data<'a>, selected: Option<&Rc<[usize]>>) -> Option<Data<'a>> {
        use crate::compiled::leaf::{Leaf, Shape};
        let bound = self.positions.bind(&data.fields, || {
            layout::count("history positions bound", self.sources.len());
            let positions = self.sources.iter().map(|name| data.fields.last_slot(name))
                .collect::<Option<layout::Slots>>()?;
            // Heavily layered declarations can have a more specific operand.
            // A projection must see the same physical receiver as a full read.
            for (source, key) in self.members.iter() {
                if !matches!(data.resolve(key), data::Read::Member(slot, _) if slot == positions[*source]) {
                    return None;
                }
            }
            Some(positions)
        });
        let positions = bound.as_ref()?;
        let rows = selected.map_or(data.rows, |at| at.len());
        let mut sources = smallvec::SmallVec::<[Leaf<'a>; 2]>::new();
        for &slot in positions {
            let leaf = &data.fields[slot].1;
            let snapshot = selected.map_or_else(|| leaf.clone(), |at| leaf.pick(at));
            // Missing or non-object snapshots have their own Lane semantics.
            if !(0..rows).all(|i| snapshot.read().shape(i) == Shape::Object) {
                return None;
            }
            sources.push(snapshot);
        }
        layout::count("history sources selected", sources.len());
        let fields = self
            .members
            .iter()
            .map(|(source, key)| {
                let suffix = &key[self.sources[*source].len() + 1..];
                (
                    key.clone(),
                    Data::materialize_member(&sources[*source], suffix),
                )
            })
            .collect();
        Some(Data::from_fields(rows, fields))
    }
}

#[test]
fn bound_history_uses_current_snapshot_and_selection() {
    use crate::compiled::leaf::Leaf;
    use serde_json::json;
    let History::Fields(plan) = HistoryFields::link(&["prior.x".into(), "prior.y".into()]) else {
        unreachable!()
    };
    let selected: Rc<[usize]> = Rc::from([1]);
    let input = |at: usize, value: i64| {
        let mut fields: Vec<_> = ["a", "b", "c", "d", "e"]
            .into_iter()
            .map(|key| (Key::from(key), Leaf::nulls(2)))
            .collect();
        fields.insert(
            at,
            (
                Key::from("prior"),
                Leaf::Any(
                    vec![
                        Variable::Null,
                        json!({"x": value, "y": 1, "unused": 99}).into(),
                    ]
                    .into(),
                ),
            ),
        );
        Data::from_fields(2, fields)
    };
    layout::record();
    for (at, value) in [(1, 17), (5, 21), (1, 29)] {
        let data = input(at, value);
        assert!(plan.project(&data, None).is_none());
        let out = plan.project(&data, Some(&selected)).unwrap();
        assert_eq!(
            out.materialize_row(0).to_value(),
            json!({"prior":{"x":value,"y":1}})
        );
    }
    let log = layout::counts();
    assert_eq!(
        log.iter()
            .filter(|e| **e == ("history positions bound", 1))
            .count(),
        2
    );
    assert_eq!(
        log.iter()
            .filter(|e| **e == ("history sources selected", 1))
            .count(),
        3
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Publication {
    Pass,
    PassUnlessEnhanced,
    Replace,
    Patch,
    PatchStages,
    Assign,
    Written,
}

#[derive(Clone, Copy)]
pub(super) enum ResultView {
    Parent,
    Capture,
    Return,
}

pub(super) struct Execution {
    pub input: Input,
    pub protection: Protection,
    pub items: Items,
    pub waves: Waves,
    pub partition: Partition,
    pub predicates: Predicates,
    pub lookup: lookup::Demand,
    pub history: History,
    pub selector_history: bool,
    pub publication: Publication,
    pub view: ResultView,
}

impl Execution {
    pub fn link(step: &Step, access: &effects::Access, proof: &proof::Operation) -> Self {
        let a = &step.action;
        let targets = Targets::link(&access.writes, access.history);
        let protection = if let Some(member) = proof.member.clone() {
            Protection::Members(member)
        } else if targets == Targets::None {
            Protection::Read
        } else if matches!(a.op, Op::Call(_)) && a.map.is_none() {
            let (selector, callee) = access.writes.split_at(access.selector);
            Protection::Child {
                selector: Targets::link(selector, a.history && !selector.is_empty()),
                callee: Targets::link(callee, access.history),
            }
        } else {
            Protection::Local(targets)
        };
        let mut waves = Waves::Together;
        let mut partition = Partition::Whole;
        let mut predicates = if !a.needs.is_empty() {
            Predicates::Demand
        } else if a.select.is_some() || a.map.is_some() {
            Predicates::Filter
        } else {
            Predicates::Dense
        };
        let items = if let Some(map) = &a.map {
            let named = map.name.is_some();
            if !access.barrier && !access.ordered && a.needs.is_empty() {
                partition = if named {
                    Partition::Members
                } else {
                    Partition::Lists
                };
            }
            waves = if access.barrier {
                if named {
                    Waves::ParentStreams
                } else {
                    Waves::ItemStreams
                }
            } else if access.ordered {
                Waves::Ordered
            } else if !access.items.is_empty() {
                Waves::Conflicts
            } else {
                Waves::Together
            };
            if named {
                if a.needs.is_empty() && matches!(a.op, Op::Lookup(_) | Op::Choose(_)) {
                    predicates = Predicates::Preselect;
                }
                let receiver = if access.ordered {
                    Receiver::Ordered
                } else if proof.member.is_some() {
                    Receiver::Candidate
                } else {
                    Receiver::Scoped
                };
                let commit = if matches!(a.op, Op::Lookup(_)) {
                    Commit::Written
                } else {
                    Commit::Assign
                };
                Items::Named(receiver, commit)
            } else {
                let borrow = access.items.is_empty();
                if a.publish.mode == Write::Patch {
                    Items::Patch {
                        borrow,
                        classify: matches!(a.op, Op::Compute(_)),
                    }
                } else {
                    Items::Collect { borrow }
                }
            }
        } else {
            Items::Rows
        };
        let history = match &a.op {
            _ if !a.history => History::None,
            Op::Call(_) => History::Inherit,
            Op::Copy | Op::Host(_) | Op::Validate(_) => History::None,
            Op::Compute(c) if c.outputs.is_empty() => History::Live,
            _ => a
                .history_fields
                .as_deref()
                .map_or(History::Snapshot, HistoryFields::link),
        };
        let view = match &a.op {
            _ if a.map.is_some() => ResultView::Capture,
            Op::Call(_) => ResultView::Return,
            Op::Copy if a.select.is_none() => ResultView::Parent,
            Op::Choose(c) if c.output.is_none() && a.select.is_none() => ResultView::Parent,
            _ => ResultView::Capture,
        };
        let publication = match a.publish.mode {
            Write::Replace
                if matches!(a.op, Op::Copy)
                    && a.remember.is_none()
                    && a.publish.path.is_none()
                    && predicates == Predicates::Dense =>
            {
                if step.observation.operands().is_some() {
                    Publication::PassUnlessEnhanced
                } else {
                    Publication::Pass
                }
            }
            Write::Replace => Publication::Replace,
            Write::Patch => Publication::Patch,
            Write::Assign if matches!(a.op, Op::Lookup(_)) => Publication::Written,
            Write::Assign => Publication::Assign,
        };
        Self {
            input: Input::link(a),
            protection,
            items,
            waves,
            partition,
            predicates,
            lookup: lookup::Demand::link(&a.needs),
            history,
            selector_history: a.history && a.select.is_some() && a.history_fields.is_none(),
            publication,
            view,
        }
    }
}

// Forwarding is unconditional for plain independent assignments. A patch
// or dotted write still needs to see the actual receiver layout. A member
// region can promote the source in place only with exclusive use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Forward {
    Direct,
    Patch,
    Dotted,
    Members,
    Promote,
}

pub(super) enum Forwarding {
    Direct,
    Members(usize),
    Separate,
}

impl Forward {
    pub fn link(step: &LinkedStep) -> Self {
        let Op::Compute(c) = &step.action.op else {
            unreachable!("fused computation")
        };
        if step.proof.member.is_some() {
            Self::Members
        } else if step.action.publish.mode == Write::Patch {
            Self::Patch
        } else if c.outputs.iter().any(|k| k.contains('.')) {
            Self::Dotted
        } else {
            Self::Direct
        }
    }
}
