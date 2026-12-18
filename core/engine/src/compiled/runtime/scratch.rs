//! Per-thread scratch storage and the Lane specialization cache.
use crate::compiled::core::special::Specialized;
use std::cell::RefCell;
use std::rc::Rc;
use zen_expression::lane::{Binding, Columns, Kind, LaneProgram, Output};
use zen_expression::Scope;

pub(super) struct Bound;

pub(crate) enum Scopes {
    Owned(Vec<Scope>),
    Blank(Rc<[Scope]>, usize),
}

impl Scopes {
    pub fn slice(&self) -> &[Scope] {
        match self {
            Scopes::Owned(scopes) => scopes,
            Scopes::Blank(scopes, rows) => &scopes[..*rows],
        }
    }
}

pub(crate) struct Outs(Vec<Output>);

impl Outs {
    const KEEP: usize = 32;

    thread_local! {
        static POOL: RefCell<Vec<Vec<Output>>> = const { RefCell::new(Vec::new()) };
    }

    pub fn take() -> Outs {
        Outs(Self::POOL.with_borrow_mut(Vec::pop).unwrap_or_default())
    }
}

impl std::ops::Deref for Outs {
    type Target = Vec<Output>;

    fn deref(&self) -> &Vec<Output> {
        &self.0
    }
}

impl std::ops::DerefMut for Outs {
    fn deref_mut(&mut self) -> &mut Vec<Output> {
        &mut self.0
    }
}

impl Drop for Outs {
    fn drop(&mut self) {
        let outs = std::mem::take(&mut self.0);
        Self::POOL.with_borrow_mut(|pool| {
            if pool.len() < Self::KEEP {
                pool.push(outs);
            }
        });
    }
}

type Programs = Specialized<(u64, Vec<Option<Kind>>), Option<Rc<LaneProgram>>>;

impl Bound {
    thread_local! {
        static SPECIALIZED: RefCell<Programs> = RefCell::new(Specialized::default());
        static BLANK: RefCell<Rc<[Scope]>> = RefCell::new(Rc::from([]));
    }

    pub fn blank(rows: usize) -> Scopes {
        Self::BLANK.with_borrow_mut(|blank| {
            if blank.len() < rows {
                *blank = (0..rows.next_power_of_two())
                    .map(|_| Scope::default())
                    .collect();
            }
            Scopes::Blank(blank.clone(), rows)
        })
    }

    pub(super) fn specialized_over(
        columns: &Columns,
        program: &LaneProgram,
        hints: Option<&[Binding]>,
    ) -> Option<Rc<LaneProgram>> {
        let p = program.program();
        let bind = |key: &str| columns.find(key).map_or(Binding::Row, Binding::Column);
        let signature: Vec<Option<Kind>> = p
            .keys
            .iter()
            .enumerate()
            .map(
                |(i, key)| match hints.map_or_else(|| bind(key), |indices| indices[i]) {
                    Binding::Column(index) => columns.get(index).map(|(_, c)| c.kind()),
                    _ => None,
                },
            )
            .collect();
        if signature
            .iter()
            .all(|k| matches!(k, None | Some(Kind::Dyn)))
        {
            return None;
        }
        Self::SPECIALIZED.with_borrow_mut(|cache| {
            cache.get_or_insert_with((p.id, signature), || {
                program.specialize_bound(columns, &bind).ok().map(Rc::new)
            })
        })
    }
}
