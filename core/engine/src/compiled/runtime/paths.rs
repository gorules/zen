//! Where the rows of a run stand. Rows which chose the same so far go
//! together, and all rows whose next step is the same one take it at once.
use super::{Arc, Graph, PerRow};
use crate::compiled::plan::{Choice, Course, Part, Plan, Turn};
use smallvec::{smallvec, SmallVec};
use std::borrow::Cow;

pub(super) struct Path<'p, P: Plan> {
    course: Arc<Course<P::Cursor>>,
    turn: usize,
    rows: Cow<'p, [usize]>,
}
impl<P: Plan> Path<'_, P> {
    fn turn(&self) -> Option<&Turn> {
        self.course.turns.get(self.turn)
    }
}
pub(super) struct Paths<'p, P: Plan> {
    plan: &'p P,
    pub all: Vec<Path<'p, P>>,
    /// The paths which take the current step.
    now: SmallVec<[usize; 1]>,
    /// The path of each row, where these are several.
    of: Vec<usize>,
    /// The courses behind rows, if steps may ask for them: each with the
    /// place of the one before it, and the last one of each row.
    behind: Vec<(Option<usize>, Arc<Course<P::Cursor>>)>,
    last: PerRow<Option<usize>>,
}
impl<'p, P: Plan> Paths<'p, P> {
    pub fn new(plan: &'p P, rows: &'p [usize]) -> Self {
        let first = Path {
            course: plan.first(),
            turn: 0,
            rows: rows.into(),
        };
        Self {
            plan,
            all: vec![first],
            now: smallvec![],
            of: vec![],
            behind: vec![],
            last: PerRow::over(if plan.remembers() { rows } else { &[] }),
        }
    }
    /// Let each row go its own way, and take them away in groups.
    pub fn divide(&mut self, size: usize) -> Vec<Vec<Path<'p, P>>> {
        let single = |path: Path<'p, P>| {
            let (course, turn) = (path.course, path.turn);
            path.rows.into_owned().into_iter().map(move |r| Path {
                course: course.clone(),
                turn,
                rows: vec![r].into(),
            })
        };
        let mut all: Vec<_> = self.all.drain(..).flat_map(single).collect();
        all.sort_by_key(|path| path.rows[0]);
        let mut all = all.into_iter();
        let group = || Some(Vec::from_iter(all.by_ref().take(size)));
        let groups = std::iter::from_fn(group).take_while(|group| !group.is_empty());
        groups.collect()
    }
    /// The next step before `end` which any row takes.
    /// Rows ahead wait for those which may still come to where they are.
    pub fn next(&mut self, end: usize, len: usize) -> Option<(usize, Part)> {
        let plan = self.plan;
        let key = |i: &usize| {
            let turn = self.all[*i].turn()?;
            Some((plan.rank(turn.index), turn.part, turn.index))
        };
        let all = 0..self.all.len();
        let first = all.clone().filter_map(|i| key(&i)).min();
        let (_, part, index) = first.filter(|(rank, ..)| *rank < end)?;
        self.now = all.filter(|i| key(i) == first).collect();
        if self.now.len() > 1 {
            self.of.resize(len, 0);
            for &i in &self.now {
                self.all[i].rows.iter().for_each(|&r| self.of[r] = i)
            }
        }
        Some((index, part))
    }
    /// The rows of the current step.
    pub fn rows(&self) -> Cow<'_, [usize]> {
        if let [i] = self.now[..] {
            return Cow::Borrowed(&self.all[i].rows);
        }
        let rows = self.now.iter().flat_map(|&i| &*self.all[i].rows);
        let mut rows: Vec<_> = rows.copied().collect();
        rows.sort_unstable();
        Cow::Owned(rows)
    }
    fn path(&self, row: usize) -> &Path<'p, P> {
        match self.now[..] {
            [i] => &self.all[i],
            _ => &self.all[self.of[row]],
        }
    }
    /// The edges by which something arrives for a row.
    pub fn incoming(&self, row: usize) -> &[usize] {
        &self.path(row).turn().expect("a turn").incoming
    }
    pub fn before(&self, row: usize) -> impl Iterator<Item = usize> + '_ {
        let path = self.path(row);
        let last = self.last.get(row).copied().flatten();
        let behind = std::iter::successors(last, |&k| self.behind[k].0);
        let behind = behind.flat_map(|k| self.behind[k].1.before(None));
        path.course.before(Some(path.turn)).chain(behind)
    }
    pub fn previous(&self, row: usize) -> Option<usize> {
        let path = self.path(row);
        path.course.previous(path.turn)
    }
    pub fn pass(&mut self) {
        for &i in &self.now {
            self.all[i].turn += 1
        }
    }
    /// Go on after a choice. Rows without one failed and are done.
    pub fn part(&mut self, mut choose: impl FnMut(&P::Cursor, usize) -> Option<Choice>) {
        let mut next: SmallVec<[Path<P>; 1]> = smallvec![];
        for &i in &self.now {
            let path = &mut self.all[i];
            let mut chosen: SmallVec<[(Choice, Vec<usize>); 1]> = smallvec![];
            for &r in &*std::mem::take(&mut path.rows) {
                let Some(choice) = choose(&path.course.at, r) else {
                    continue;
                };
                if let Some(last) = self.last.get_mut(r) {
                    self.behind.push((*last, path.course.clone()));
                    *last = Some(self.behind.len() - 1)
                }
                match chosen.iter_mut().rfind(|(known, _)| *known == choice) {
                    Some((_, rows)) => rows.push(r),
                    None => chosen.push((choice, vec![r])),
                }
            }
            path.turn += 1;
            for (choice, rows) in chosen {
                let course = self.plan.after(&path.course, choice);
                if let Some(known) = next.iter_mut().find(|p| Arc::ptr_eq(&p.course, &course)) {
                    known.rows.to_mut().extend(rows);
                    known.rows.to_mut().sort_unstable()
                } else {
                    let (turn, rows) = (0, rows.into());
                    next.push(Path { course, turn, rows })
                }
            }
        }
        let mut next = next.into_iter();
        for (&i, path) in self.now.iter().zip(&mut next) {
            self.all[i] = path
        }
        self.all.extend(next);
        if self.now.len() > 1 {
            self.all.retain(|path| path.turn().is_some())
        }
    }
}
impl Paths<'_, Graph> {
    /// Whether nodes with effects are ahead of a row.
    pub fn serial(&self) -> bool {
        let mut all = self.all.iter();
        all.any(|path| path.course.serial(self.plan, path.turn))
    }
}
