//! A physical selection can introduce multiple independent receivers for
//! the same stored row. A Lane issue only borrows existing occurrences.
//! Keep this distinction when composing physical dictionaries and when a
//! projection moves the selection from a record to one of its members.
use super::{Bits, Leaf, List, Picked};
use crate::compiled::core::list::Positions;
use smallvec::SmallVec;
use std::cell::{Cell, RefCell};
use std::num::NonZeroU64;
use std::rc::Rc;
use zen_expression::Variable;

// Positions are reusable data. Two independent gathers may even borrow
// the very same allocation. Their projections, in contrast, must agree.
// All these views are Rc-local. No ticket allocation or buffer pinning.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub(super) struct Identity(NonZeroU64);

impl Default for Identity {
    fn default() -> Self {
        thread_local! {
            static SEQUENCE: Cell<u64> = const { Cell::new(0) };
        }
        SEQUENCE.with(|sequence| {
            let id = NonZeroU64::new(sequence.get().wrapping_add(1))
                .expect("selection identities exhausted");
            sequence.set(id.get());
            Self(id)
        })
    }
}

// Only a gather of actual reconstructed lists needs mutable storage.
// Key cells by the source and the path through earlier selections too:
// two different fields of a picked object can select the same list.
type CellKey = SmallVec<[(Identity, usize); 2]>;

#[derive(Debug, Default)]
struct Shells {
    first: RefCell<ahash::HashMap<CellKey, usize>>,
    rows: RefCell<ahash::HashMap<CellKey, Variable>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Coordinates {
    pub(super) id: Identity,
    arrays: Option<Rc<Shells>>,
    weave: bool,
}

impl Coordinates {
    fn active(&self) -> bool {
        self.arrays
            .as_ref()
            .is_some_and(|cache| !cache.rows.borrow().is_empty())
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Occurrences {
    New(Coordinates),
    Borrowed,
    Through(Rc<Composition>),
    Projected(Rc<Projection>),
    Dictionary(Rc<Dictionary>),
}

// Only a chain of dictionaries needs this. A single wrapper already
// carries its logical row in the selected key. Further wrappers may
// collapse distinct rows onto the same key of the final wrapper.
#[derive(Debug)]
pub(crate) struct Dictionary {
    source: Coordinates,
    logical: Positions,
    parents: Occurrences,
}

#[derive(Debug)]
pub(crate) struct Composition {
    outer: (Positions, Occurrences),
    inner: (Positions, Occurrences),
}

// Only indirect projections need per-row metadata, and only when their
// parent has a logical selection that cannot travel with a stored child.
#[derive(Debug, Default)]
pub(crate) struct Projection {
    paths: ahash::HashMap<usize, Path>,
    arrays: ahash::HashMap<Identity, Rc<Shells>>,
}

impl Projection {
    pub(super) fn retain(&mut self, row: usize, path: Path) {
        if !path.0.is_empty() {
            for (view, _) in &path.0 {
                if let Some(arrays) = &view.arrays {
                    self.arrays.entry(view.id).or_insert_with(|| arrays.clone());
                }
            }
            self.paths.insert(row, path);
        }
    }

    pub(super) fn finish(self) -> Occurrences {
        if self.paths.is_empty() {
            Occurrences::Borrowed
        } else {
            Occurrences::Projected(Rc::new(self))
        }
    }
}

impl Occurrences {
    pub(crate) fn gather(plain: bool) -> Self {
        Self::New(Coordinates {
            arrays: plain.then(Default::default),
            ..Default::default()
        })
    }

    pub(super) fn weave(plain: bool) -> Self {
        Self::New(Coordinates {
            arrays: plain.then(Default::default),
            weave: true,
            ..Default::default()
        })
    }

    // A real gather always owns fresh arrays. A weave can also retain
    // arrays of its pieces. A borrowed issue only follows the inner view.
    pub(super) fn active(&self) -> Option<bool> {
        match self {
            Self::Borrowed => None,
            Self::New(view) if view.weave => view.active().then_some(true),
            Self::New(view) => Some(view.active()),
            Self::Through(pair) => pair.outer.1.active().or_else(|| pair.inner.1.active()),
            Self::Projected(projection) => projection
                .arrays
                .values()
                .any(|s| !s.rows.borrow().is_empty())
                .then_some(true),
            Self::Dictionary(binding) => binding.parents.active(),
        }
    }

    pub(crate) fn dictionary(&self, input: &super::Input<'_>, logical: &Positions) -> Self {
        Self::Dictionary(Rc::new(Dictionary {
            source: input.members().source.get_or_init(Default::default).clone(),
            logical: logical.clone(),
            parents: self.clone(),
        }))
    }

    pub(crate) fn through(&self, outer: &Positions, inner: &Positions, mode: &Self) -> Self {
        if matches!((self, mode), (Self::Borrowed, Self::Borrowed)) {
            return Self::Borrowed;
        }
        Self::Through(Rc::new(Composition {
            outer: (outer.clone(), self.clone()),
            inner: (inner.clone(), mode.clone()),
        }))
    }

    fn append(&self, row: usize, path: &mut Path) {
        match self {
            Self::Borrowed => {}
            Self::New(view) => path.0.push((view.clone(), row)),
            Self::Through(pair) => {
                let at = path.pick(&pair.outer.0, &pair.outer.1, row);
                path.pick(&pair.inner.0, &pair.inner.1, at);
            }
            Self::Projected(projection) => {
                if let Some(ancestor) = projection.paths.get(&row) {
                    path.0.extend(ancestor.0.iter().cloned());
                }
            }
            Self::Dictionary(binding) => {
                let at = path.pick(&binding.logical, &binding.parents, row);
                path.0.push((binding.source.clone(), at));
            }
        }
    }
}

#[derive(Clone, Default, Debug)]
pub(crate) struct Path(pub(super) SmallVec<[(Coordinates, usize); 2]>);

impl Path {
    fn pick(&mut self, positions: &Positions, mode: &Occurrences, row: usize) -> usize {
        mode.append(row, self);
        positions.at(row)
    }

    // Borrowed rows have no entry. A weave keeps its pieces' first
    // occurrences and gives repeats their own shells. Never register a
    // primary on a metadata read.
    pub(crate) fn lent(&self, source: &List<'_>, at: usize) -> Option<Variable> {
        self.list(source, at, false)
    }

    pub(super) fn list(&self, source: &List<'_>, at: usize, lend: bool) -> Option<Variable> {
        if self.0.is_empty() {
            return if lend {
                Some(source.lane_row(at))
            } else {
                source.lent(at)
            };
        }
        let mut key = CellKey::new();
        key.push((source.id, at));
        let mut owner = None;
        for (view, logical) in self.0.iter().rev() {
            let Some(arrays) = &view.arrays else { continue };
            if view.weave {
                let first = if lend {
                    *arrays
                        .first
                        .borrow_mut()
                        .entry(key.clone())
                        .or_insert(*logical)
                } else {
                    arrays.first.borrow().get(&key).copied().unwrap_or(*logical)
                };
                if first == *logical {
                    continue;
                }
            }
            owner = Some(arrays);
            key.push((view.id, *logical));
        }
        match (owner, lend) {
            (None, true) => Some(source.lane_row(at)),
            (None, false) => source.lent(at),
            (Some(arrays), true) => {
                if let Some(value) = arrays.rows.borrow().get(&key) {
                    return Some(value.clone());
                }
                let value = source.materialize(at);
                arrays.rows.borrow_mut().insert(key, value.clone());
                Some(value)
            }
            (Some(arrays), false) => arrays.rows.borrow().get(&key).cloned(),
        }
    }

    pub(super) fn parent(pick: &Picked<'_>, row: usize) -> Self {
        let mut path = Self::default();
        path.pick(&pick.positions, &pick.occurrences, row);
        path
    }

    pub(super) fn of(source: &Leaf<'_>, row: usize) -> Self {
        let mut path = Self::default();
        let mut found = path.extend(source, row);
        while let Some((Leaf::Dated(date), at)) = found {
            found = path.extend(date.active(), at);
        }
        path
    }

    // Walk only the selected row. At a structural boundary the caller
    // chooses the live member and appends its own selection to this path.
    pub(crate) fn extend<'s, 'a>(
        &mut self,
        source: &'s Leaf<'a>,
        row: usize,
    ) -> Option<(&'s Leaf<'a>, usize)> {
        match source {
            Leaf::Masked(mask) if !Bits::get(&mask.mask, row) => None,
            Leaf::Masked(mask) => self.extend(&mask.inner, row),
            Leaf::Scattered(view) => {
                self.extend(&view.inner, view.positions.binary_search(&row).ok()?)
            }
            Leaf::Picked(pick) => {
                let at = self.pick(&pick.positions, &pick.occurrences, row);
                self.extend(&pick.source, at)
            }
            Leaf::Stitched(view) => {
                view.occurrences.append(row, self);
                let (piece, at) = view.located.at(row);
                self.extend(&view.sources[piece], at)
            }
            _ => Some((source, row)),
        }
    }
}

impl<'a> Leaf<'a> {
    // The physical positions of a selected object and the owning
    // occurrence of each member array are independent coordinates.
    pub(crate) fn member_occurrences(&self, rows: &[usize]) -> Occurrences {
        let mut projection = Projection::default();
        for (local, &row) in rows.iter().enumerate() {
            projection.retain(local, Path::of(self, row));
        }
        projection.finish()
    }

    // A peer group can discard unrelated physical sources. Its caller
    // already selected these rows, including any repeated occurrences.
    pub(crate) fn project_origins(&self, base: &Self, rows: Rc<[usize]>) -> Self {
        let mut projection = Projection::default();
        for row in 0..rows.len() {
            projection.retain(row, Path::of(self, row));
        }
        if projection.paths.is_empty()
            && rows.len() == base.len()
            && rows.iter().copied().eq(0..rows.len())
        {
            base.clone()
        } else {
            base.select_as(&Positions::Rows(rows), &projection.finish())
        }
    }
}
