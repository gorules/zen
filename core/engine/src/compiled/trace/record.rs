use super::batch::{Cols, Facts, ResultKeys};
use super::collect::{Fact, Level};
use crate::compiled::leaf::Leaf;
use smallvec::SmallVec;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

pub(crate) type Results = (Arc<[Arc<str>]>, Vec<Leaf<'static>>);
pub(crate) type RuleHits = Vec<SmallVec<[u32; 4]>>;

#[derive(Default)]
pub(crate) struct KernelFacts {
    first: Option<Vec<Option<u32>>>,
    hits: Option<RuleHits>,
    results: Option<Results>,
    entries: Option<Vec<Option<Leaf<'static>>>>,
    rows: Option<Vec<Fact>>,
    spans: Option<Vec<(usize, u32, u32)>>,
    calls: usize,
}

pub(crate) struct Probe {
    facts: RefCell<KernelFacts>,
}

pub(crate) enum LoopBody {
    Results(Arc<ResultKeys>),
    Table { first: bool },
    Other,
}

impl Probe {
    pub(crate) fn new() -> Rc<Self> {
        Rc::new(Self {
            facts: RefCell::new(KernelFacts::default()),
        })
    }

    pub(crate) fn record_hits(&self, hits: Option<RuleHits>) {
        let mut facts = self.facts.borrow_mut();
        facts.calls += 1;
        facts.hits = hits;
    }

    pub(crate) fn record_first(&self, rules: Vec<Option<u32>>) {
        let mut facts = self.facts.borrow_mut();
        facts.calls += 1;
        facts.first = Some(rules);
    }

    pub(crate) fn record_results(&self, keys: &Arc<[Arc<str>]>, leaves: &[Leaf<'_>]) {
        let owned: Option<Vec<Leaf<'static>>> = leaves
            .iter()
            .map(|leaf| match leaf {
                Leaf::Typed(array) => Some(Leaf::Typed(array.clone())),
                Leaf::Any(values) => Some(Leaf::Any(values.clone())),
                _ => None,
            })
            .collect();
        let mut facts = self.facts.borrow_mut();
        facts.calls += 1;
        facts.results = owned.map(|leaves| (keys.clone(), leaves));
    }

    pub(crate) fn record_entries(&self, leaves: Vec<Option<Leaf<'_>>>) {
        let owned: Option<Vec<Option<Leaf<'static>>>> = leaves
            .into_iter()
            .map(|leaf| match leaf {
                None => Some(None),
                Some(Leaf::Typed(array)) => Some(Some(Leaf::Typed(array))),
                Some(Leaf::Any(values)) => Some(Some(Leaf::Any(values))),
                Some(_) => None,
            })
            .collect();
        let mut facts = self.facts.borrow_mut();
        facts.calls += 1;
        facts.entries = owned;
    }

    pub(crate) fn record_row_results(&self, keys: &Arc<[Arc<str>]>, rows: Vec<Vec<Variable>>) {
        let facts_of = rows
            .into_iter()
            .map(|values| Fact::Results(keys.iter().cloned().zip(values).collect()))
            .collect();
        let mut facts = self.facts.borrow_mut();
        facts.calls += 1;
        facts.rows = Some(facts_of);
    }

    pub(crate) fn record_spans(&self, spans: &[(usize, usize, usize)]) {
        self.facts.borrow_mut().spans = Some(
            spans
                .iter()
                .map(|&(row, start, end)| (row, start as u32, (end - start) as u32))
                .collect(),
        );
    }

    pub(crate) fn restore(&self, facts: KernelFacts) {
        *self.facts.borrow_mut() = facts;
    }

    pub(crate) fn finish(&self) -> KernelFacts {
        std::mem::take(&mut *self.facts.borrow_mut())
    }
}

impl KernelFacts {
    pub(crate) fn picked(self, at: &[usize]) -> Self {
        fn pick<T: Clone>(values: &[T], at: &[usize]) -> Option<Vec<T>> {
            at.iter().map(|&i| values.get(i).cloned()).collect()
        }
        Self {
            first: self.first.and_then(|first| pick(&first, at)),
            hits: self.hits.and_then(|hits| pick(&hits, at)),
            results: self.results.and_then(|(keys, leaves)| {
                let positions: Rc<[usize]> = at.into();
                leaves
                    .iter()
                    .all(|leaf| at.iter().all(|&i| i < leaf.len()))
                    .then(|| {
                        (
                            keys,
                            leaves.iter().map(|leaf| leaf.pick(&positions)).collect(),
                        )
                    })
            }),
            entries: self.entries.and_then(|entries| {
                let positions: Rc<[usize]> = at.into();
                entries
                    .into_iter()
                    .map(|leaf| match leaf {
                        None => Some(None),
                        Some(leaf) => at
                            .iter()
                            .all(|&i| i < leaf.len())
                            .then(|| Some(leaf.pick(&positions))),
                    })
                    .collect()
            }),
            rows: self.rows.and_then(|rows| pick(&rows, at)),
            spans: None,
            calls: self.calls,
        }
    }

    fn total(&self) -> usize {
        self.spans
            .iter()
            .flatten()
            .map(|&(_, start, count)| (start + count) as usize)
            .max()
            .unwrap_or(0)
    }

    fn tabled(&self) -> bool {
        self.first.is_some() || self.hits.is_some()
    }

    fn items(&self) -> Option<Vec<Fact>> {
        if self.tabled() {
            return None;
        }
        self.spans.as_ref()?;
        let total = self.total();
        if total == 0 {
            return Some(Vec::new());
        }
        if self.calls != 1 {
            return None;
        }
        if let Some(rows) = self.rows.as_ref().filter(|rows| rows.len() >= total) {
            return Some(rows[..total].to_vec());
        }
        if let Some((keys, leaves)) = self
            .results
            .as_ref()
            .filter(|(_, leaves)| leaves.iter().all(|leaf| leaf.len() >= total))
        {
            return Some(
                (0..total)
                    .map(|item| {
                        Fact::Results(
                            keys.iter()
                                .cloned()
                                .zip(leaves.iter().map(|leaf| leaf.get(item)))
                                .collect(),
                        )
                    })
                    .collect(),
            );
        }
        let first = self.first.as_ref().filter(|first| first.len() >= total)?;
        Some(
            first[..total]
                .iter()
                .map(|rule| match rule {
                    Some(rule) => Fact::Hit(*rule),
                    None => Fact::None,
                })
                .collect(),
        )
    }

    fn joined_spans(&self, other: &KernelFacts) -> Option<Vec<(usize, u32, u32)>> {
        let offset = self.total() as u32;
        Some(
            self.spans
                .as_ref()?
                .iter()
                .copied()
                .chain(
                    other
                        .spans
                        .as_ref()?
                        .iter()
                        .map(|&(row, start, count)| (row, start + offset, count)),
                )
                .collect(),
        )
    }

    fn concat<T>(
        head: Option<Vec<T>>,
        head_len: usize,
        tail: Option<Vec<T>>,
        tail_len: usize,
    ) -> Result<Option<Vec<T>>, ()> {
        match (head, tail) {
            (None, None) => Ok(None),
            (Some(head), None) if head.len() == head_len && tail_len == 0 => Ok(Some(head)),
            (None, Some(tail)) if tail.len() == tail_len && head_len == 0 => Ok(Some(tail)),
            (Some(mut head), Some(tail)) if head.len() == head_len && tail.len() == tail_len => {
                head.extend(tail);
                Ok(Some(head))
            }
            _ => Err(()),
        }
    }

    pub(crate) fn joined(self, other: KernelFacts) -> KernelFacts {
        let refused = KernelFacts {
            calls: self.calls + other.calls,
            ..KernelFacts::default()
        };
        let Some(spans) = self.joined_spans(&other) else {
            return refused;
        };
        if self.tabled() || other.tabled() {
            let (a, b) = (self.total(), other.total());
            let joined = (|| {
                Ok::<_, ()>(KernelFacts {
                    first: Self::concat(self.first, a, other.first, b)?,
                    hits: Self::concat(self.hits, a, other.hits, b)?,
                    spans: Some(spans),
                    calls: 1,
                    ..KernelFacts::default()
                })
            })();
            return joined.unwrap_or(refused);
        }
        let (Some(head), Some(tail)) = (self.items(), other.items()) else {
            return refused;
        };
        KernelFacts {
            rows: Some(head.into_iter().chain(tail).collect()),
            spans: Some(spans),
            calls: 1,
            ..KernelFacts::default()
        }
    }

    pub(crate) fn loop_facts<'x>(
        self,
        rows: &[usize],
        inner: LoopBody,
    ) -> Result<Facts<'x>, &'static str> {
        if self.calls != 1 {
            return Err("evaluated outside the batch kernels");
        }
        let recorded = self.spans.as_ref().ok_or("loop spans not captured")?;
        let mut by_row: Vec<Option<(u32, u32)>> = Vec::new();
        for &(row, start, count) in recorded {
            if by_row.len() <= row {
                by_row.resize(row + 1, None);
            }
            by_row[row] = Some((start, count));
        }
        let spans: Rc<[(u32, u32)]> = rows
            .iter()
            .map(|&row| by_row.get(row).copied().flatten())
            .collect::<Option<_>>()
            .ok_or("loop row without a span")?;
        let end = spans
            .iter()
            .map(|&(start, count)| (start + count) as usize)
            .max()
            .unwrap_or(0);
        if let LoopBody::Table { first } = inner {
            let count = match first {
                true => self.first.as_ref().map(Vec::len),
                false => self.hits.as_ref().map(Vec::len),
            }
            .filter(|count| *count >= end)
            .ok_or("loop table rules not captured")?;
            let facts = self.table(first, count)?;
            return Ok(Facts::Loop(spans, Box::new(facts)));
        }
        if matches!(inner, LoopBody::Other) {
            return Err("loop");
        }
        if let Some(items) = &self.rows {
            if items.len() < end {
                return Err("loop");
            }
            return Ok(Facts::Rows(
                spans
                    .iter()
                    .map(|&(start, count)| {
                        Fact::Items(items[start as usize..(start + count) as usize].into())
                    })
                    .collect(),
            ));
        }
        let inner = match inner {
            LoopBody::Results(keys) => {
                let (_, leaves) = self
                    .results
                    .filter(|(_, leaves)| leaves.iter().all(|leaf| leaf.len() >= end))
                    .ok_or("loop")?;
                Facts::Results((keys, Cols::Owned(leaves)))
            }
            LoopBody::Table { .. } | LoopBody::Other => return Err("loop"),
        };
        Ok(Facts::Loop(spans, Box::new(inner)))
    }

    pub(crate) fn entry_facts(
        self,
        count: usize,
    ) -> Result<Vec<Option<Leaf<'static>>>, &'static str> {
        if self.calls != 1 {
            return Err("evaluated outside the batch kernels");
        }
        self.entries
            .filter(|entries| entries.iter().flatten().all(|leaf| leaf.len() >= count))
            .ok_or("expression results not captured")
    }

    pub(crate) fn table_facts<'x>(
        self,
        first: bool,
        count: usize,
    ) -> Result<Facts<'x>, &'static str> {
        if self.calls != 1 {
            return Err("evaluated outside the batch kernels");
        }
        self.table(first, count)
    }

    fn table<'x>(self, first: bool, count: usize) -> Result<Facts<'x>, &'static str> {
        match first {
            true => self
                .first
                .filter(|first| first.len() == count)
                .map(Facts::First)
                .ok_or("table rules not captured"),
            false => self
                .hits
                .filter(|hits| hits.len() == count)
                .map(Facts::Collected)
                .ok_or("collected rules not captured"),
        }
    }
}

pub(crate) type Recording = Level;

#[derive(Default)]
pub(crate) struct NodeRecorder {
    fact: RefCell<Fact>,
}

impl NodeRecorder {
    pub(crate) fn data(&self, data: Variable) {
        self.set(Fact::Data(data));
    }

    pub(crate) fn sub_decision(&self, recording: Recording) {
        self.set(Fact::Sub(Rc::new(recording)));
    }

    pub(crate) fn item(&self, data: Option<Variable>) -> Fact {
        match (self.take(), data) {
            (Fact::None, Some(data)) => Fact::Data(data),
            (fact, _) => fact,
        }
    }

    pub(crate) fn items(&self, items: Vec<Fact>) {
        self.set(Fact::Items(items.into()));
    }

    pub(crate) fn take(&self) -> Fact {
        std::mem::take(&mut *self.fact.borrow_mut())
    }

    pub(crate) fn finish(self, data: Option<&Variable>) -> Fact {
        match (self.fact.into_inner(), data) {
            (Fact::None, Some(data)) if !matches!(data, Variable::Null) => Fact::Data(data.clone()),
            (fact, _) => fact,
        }
    }

    fn set(&self, fact: Fact) {
        *self.fact.borrow_mut() = fact;
    }
}

/// The scheduler owns its recorder. Building payloads, cloning selections and
/// sampling the clock all belong inside the closure, after the disabled check.
pub(crate) trait Observe<T> {
    fn record(&mut self, event: impl FnOnce(&mut T));
}

impl<T> Observe<T> for Option<Box<T>> {
    #[inline]
    fn record(&mut self, event: impl FnOnce(&mut T)) {
        if let Some(recorder) = self.as_deref_mut() {
            event(recorder);
        }
    }
}

#[test]
fn observation_is_lazy() {
    let mut trace: Option<Box<usize>> = None;
    trace.record(|_| panic!("disabled trace evaluated its payload"));
    trace = Some(Box::new(0));
    trace.record(|count| *count += 1);
    assert_eq!(trace.as_deref(), Some(&1));
}
