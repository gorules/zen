use super::*;
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::{borrow::Cow, collections::BTreeMap};

pub(in crate::compiled) struct Dispatch {
    pub addresses: Vec<Address>,
    pub residual: Vec<u64>,
    pub settled: Vec<bool>,
    pub lazy: bool,
    pub single: bool,
    grid: Option<Verdicts>,
}
#[derive(Clone)]
pub(in crate::compiled) struct Verdicts {
    width: usize,
    words: Vec<(u64, u64)>,
    pub hits: Vec<Hit>,
}
#[derive(Clone, Copy, PartialEq)]
pub(in crate::compiled) enum Hit {
    Miss,
    Case(usize),
    Undecided,
}
impl Verdicts {
    fn words(&self, i: usize) -> &[(u64, u64)] {
        &self.words[i * self.width..(i + 1) * self.width]
    }
    pub fn exact(&self, i: usize) -> bool {
        self.words(i).iter().all(|(_, open)| *open == 0)
    }
}
impl Dispatch {
    const GRID: usize = 4096;

    fn tabulate(&mut self) {
        let mut size = 1usize;
        for address in &mut self.addresses {
            address.stride = size;
            size = size.saturating_mul(address.marks.len())
        }
        if size.saturating_mul(self.residual.len()) <= Self::GRID {
            let classes = |a: &Address| (0..size).map(|i| i / a.stride % a.marks.len()).collect();
            self.grid = Some(self.combine(&self.addresses.iter().map(classes).collect::<Vec<_>>()))
        }
    }
    fn combine(&self, found: &[Vec<usize>]) -> Verdicts {
        let width = self.residual.len();
        let mut words = vec![(!0, 0); found[0].len() * width];
        // A test that may fail holds back the rest of its own cell. Another
        // cell can still rule the case out.
        let mut held = vec![0; words.len()];
        let mut column = 0;
        for (address, classes) in self.addresses.iter().zip(found) {
            if std::mem::replace(&mut column, address.column) != address.column {
                held.fill(0)
            }
            let rows = words
                .chunks_exact_mut(width)
                .zip(held.chunks_exact_mut(width));
            for ((words, held), &class) in rows.zip(classes) {
                let sets = address.sets(class);
                for (((live, open), held), (pass, unknown)) in words.iter_mut().zip(held).zip(sets)
                {
                    *live &= pass | unknown | *held;
                    *held |= unknown;
                    *open |= unknown;
                }
            }
        }
        let hits = words.chunks_exact(width).map(|row| self.hit(row)).collect();
        Verdicts { width, words, hits }
    }
    fn hit(&self, words: &[(u64, u64)]) -> Hit {
        let Some(w) = words.iter().position(|(live, _)| *live != 0) else {
            return Hit::Miss;
        };
        let (live, open) = words[w];
        let bit = live.trailing_zeros() as usize;
        let case = w * 64 + bit;
        let sure = (open | self.residual[w]) >> bit & 1 == 0;
        match sure && self.single && self.settled[case] {
            true => Hit::Case(case),
            false => Hit::Undecided,
        }
    }
    pub fn resolve(&self, found: &[Vec<usize>]) -> (Cow<'_, Verdicts>, Vec<usize>) {
        let n = found[0].len();
        let Some(grid) = &self.grid else {
            return (Cow::Owned(self.combine(found)), (0..n).collect());
        };
        let mut cells = vec![0; n];
        for (address, classes) in self.addresses.iter().zip(found) {
            for (cell, class) in cells.iter_mut().zip(classes) {
                *cell += class * address.stride
            }
        }
        (Cow::Borrowed(grid), cells)
    }
    /// The cases a row can still hit, and whether no test of them is left.
    pub fn open<'v>(
        &'v self,
        verdicts: &'v Verdicts,
        i: usize,
        whole: bool,
    ) -> impl Iterator<Item = (usize, bool)> + 'v {
        let words = verdicts.words(i).iter().zip(&self.residual).enumerate();
        let cases = words.flat_map(move |(w, (&(live, open), residual))| {
            let live = if whole { !0 } else { live };
            Bits(live).map(move |bit| (w * 64 + bit, !whole && (open | residual) >> bit & 1 == 0))
        });
        cases.take_while(|&(case, _)| case < self.settled.len())
    }
}
struct Bits(u64);
impl Iterator for Bits {
    type Item = usize;
    fn next(&mut self) -> Option<usize> {
        let bit = self.0.trailing_zeros() as usize;
        self.0 &= self.0.checked_sub(1)?;
        Some(bit)
    }
}
/// A field, and the slot whose records make what it is read from one, or the
/// input which has to be evaluated for it.
#[derive(Clone, Copy, PartialEq)]
pub(in crate::compiled) struct Subject {
    pub slot: Slot,
    pub root: Option<Slot>,
    pub input: Option<usize>,
}
pub(in crate::compiled) struct Address {
    pub subject: Subject,
    pub column: usize,
    pub classes: Classes,
    stride: usize,
    untested: Vec<u64>,
    marks: Vec<Vec<Mark>>,
}
#[derive(Clone, Copy)]
struct Mark {
    word: usize,
    pass: u64,
    open: u64,
}
struct Rule<'v> {
    case: usize,
    test: &'v lane::Test,
    guarded: bool,
}

#[derive(Default)]
pub(in crate::compiled) struct Classes {
    texts: HashMap<String, usize>,
    numbers: Vec<Decimal>,
    integers: Option<Vec<i64>>,
}
impl Classes {
    pub const NULL: usize = 0;
    const FLAGS: usize = 1;
    const RECORD: usize = 3;
    const TEXT: usize = 4;
    pub const OPEN: usize = 5;
    const LISTED: usize = 6;

    fn rank(&self, found: Result<usize, usize>) -> usize {
        let gaps = Self::LISTED + self.texts.len();
        gaps + found.map_or_else(|i| 2 * i, |i| 2 * i + 1)
    }
    pub fn integer(&self, n: i64) -> usize {
        self.rank(match &self.integers {
            Some(list) => list.binary_search(&n),
            None => self.numbers.binary_search(&n.into()),
        })
    }
    pub fn number(&self, n: &Decimal) -> usize {
        self.rank(self.numbers.binary_search(n))
    }
    pub fn text(&self, text: &str) -> usize {
        self.texts.get(text).copied().unwrap_or(Self::TEXT)
    }
    pub fn find(&self, v: &Cell) -> usize {
        match v {
            Cell::Missing | Cell::Null => Self::NULL,
            Cell::Bool(b) => Self::FLAGS + *b as usize,
            Cell::Number(n) => self.number(n),
            Cell::Dynamic(_) => Self::OPEN,
            v => match v.text() {
                Some(text) => self.text(text),
                None if v.is_record() || v.list_len().is_some() => Self::RECORD,
                None => Self::OPEN,
            },
        }
    }
    fn samples(&self) -> Vec<Option<Cell<'_>>> {
        let longest = self.texts.keys().map(String::len).max().unwrap_or(0);
        let unlisted = String::from_utf8(vec![0; longest + 1]).expect("text");
        let mut list = vec![
            Some(Cell::Null),
            Some(Cell::Bool(false)),
            Some(Cell::Bool(true)),
            Some(Cell::EmptyRecord),
            Some(Cell::String(unlisted.as_str().into())),
            None,
        ];
        let mut texts: Vec<_> = self.texts.iter().collect();
        texts.sort_unstable_by_key(|(_, class)| **class);
        list.extend(texts.into_iter().map(|(text, _)| Some(Cell::Text(text))));
        let number = |n: Option<Decimal>| n.map(Cell::Number);
        list.push(number(match self.numbers.first() {
            Some(n) => n.checked_sub(Decimal::ONE).filter(|gap| gap < n),
            None => Some(Decimal::ZERO),
        }));
        for (i, n) in self.numbers.iter().enumerate() {
            list.push(number(Some(*n)));
            list.push(number(match self.numbers.get(i + 1) {
                Some(next) => n
                    .checked_add(*next)
                    .map(|sum| sum / Decimal::TWO)
                    .filter(|gap| n < gap && gap < next),
                None => n.checked_add(Decimal::ONE).filter(|gap| n < gap),
            }))
        }
        list
    }
}
impl Address {
    pub fn sets(&self, class: usize) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut marks = self.marks[class].iter().peekable();
        (self.untested.iter().enumerate()).map(move |(word, untested)| {
            let mark = marks.next_if(|mark| mark.word == word);
            mark.map_or((*untested, 0), |mark| (mark.pass, mark.open))
        })
    }
    /// The cases with a test that this class does not pass.
    pub fn failed(&self, class: usize) -> impl Iterator<Item = usize> + '_ {
        let sets = self.sets(class).enumerate();
        sets.flat_map(|(w, (pass, _))| Bits(!pass).map(move |bit| w * 64 + bit))
    }
    fn build(subject: Subject, column: usize, rules: &[Rule], cases: usize) -> Self {
        let mut classes = Classes::default();
        for rule in rules {
            rule.test.constants(&mut |v| {
                if let Cell::Number(n) = v {
                    classes.numbers.push(n)
                } else if let Some(text) = v.text() {
                    let next = Classes::LISTED + classes.texts.len();
                    classes.texts.entry(text.into()).or_insert(next);
                }
            })
        }
        classes.numbers.sort_unstable();
        classes.numbers.dedup();
        classes.integers = (classes.numbers.iter())
            .map(|n| n.to_i64().filter(|_| n.is_integer()))
            .collect();
        let mut untested: Vec<_> = (0..cases.div_ceil(64))
            .map(|w| !0 >> (64 - (cases - w * 64).min(64)))
            .collect();
        for rule in rules {
            untested[rule.case / 64] &= !(1 << (rule.case % 64))
        }
        let samples = classes.samples();
        // An outcome changes only at a constant, in the gap after it, and where
        // a gap without a sample ends.
        let mut turns = vec![vec![]; samples.len()];
        for tests in rules.chunk_by(|a, b| a.case == b.case) {
            let gaps = Classes::LISTED + classes.texts.len();
            let mut starts: Vec<_> = (0..=Classes::LISTED).chain([gaps, gaps + 1]).collect();
            for rule in tests {
                let mut start = |v| starts.extend((classes.find(&v)..).take(3));
                rule.test.constants(&mut start)
            }
            starts.retain(|&class| class < samples.len());
            starts.sort_unstable();
            starts.dedup();
            let mut last = Some(false);
            for class in starts {
                let outcome = samples[class].as_ref().and_then(|v| {
                    tests.iter().try_fold(true, |all, rule| {
                        let passed = rule.test.check(v)?;
                        (passed || !rule.guarded).then_some(all && passed)
                    })
                });
                if std::mem::replace(&mut last, outcome) != outcome {
                    turns[class].push((tests[0].case, outcome))
                }
            }
        }
        let mut current = BTreeMap::new();
        let sweep = turns.into_iter().map(|turns| {
            for (case, outcome) in turns {
                let (word, bit) = (case / 64, case % 64);
                let failed = (untested[word], 0);
                let (pass, open) = current.entry(word).or_insert(failed);
                *pass = *pass & !(1 << bit) | u64::from(outcome == Some(true)) << bit;
                *open = *open & !(1 << bit) | u64::from(outcome.is_none()) << bit;
                if (*pass, *open) == failed {
                    current.remove(&word);
                }
            }
            let mark = |(&word, &(pass, open))| Mark { word, pass, open };
            current.iter().map(mark).collect()
        });
        let marks = sweep.collect();
        drop(samples);
        Self {
            subject,
            column,
            classes,
            stride: 1,
            untested,
            marks,
        }
    }
}

impl Compiler {
    pub(super) fn optimize(&self, op: &mut Op) {
        let Op::Switch(s) = op else { return };
        if s.reference.is_some() || s.expressions().any(|e| e.draws()) {
            return;
        }
        let strict = matches!(s.mode, Mode::Fields | Mode::Match);
        let mut addresses: Vec<(Subject, usize, Vec<Rule>)> = vec![];
        let mut residual = vec![0; s.cases.len().div_ceil(64)];
        for (case, c) in s.cases.iter().enumerate() {
            let mut open = false;
            for (column, test) in c.tests.iter().enumerate() {
                let Some(test) = test else { continue };
                let Some(tests) = self.addressed(s.inputs.get(column), column, test) else {
                    open = true;
                    continue;
                };
                let (mut last, mut guarded) = (0, false);
                for (subject, test) in tests {
                    let same =
                        |a: &(Subject, usize, _)| a.0 == subject && (!strict || a.1 == column);
                    let found = addresses.iter().position(same);
                    let index = found.unwrap_or(addresses.len());
                    if found.is_none() {
                        addresses.push((subject, column, vec![]))
                    }
                    if strict && index < last {
                        (open, guarded) = (true, true);
                        continue;
                    }
                    last = index;
                    addresses[index].2.push(Rule {
                        case,
                        test,
                        guarded,
                    })
                }
            }
            residual[case / 64] |= u64::from(open) << (case % 64)
        }
        if addresses.is_empty() {
            return;
        }
        addresses.sort_by_key(|(_, column, _)| *column);
        let constant = |e: &Expr| e.literal().is_some();
        let settled = |c: &Case| {
            !matches!(s.mode, Mode::First | Mode::Collect)
                || c.values.iter().flatten().all(constant)
        };
        let reached = |j: usize| {
            let tests = s.cases.first().map(|c| &c.tests[..=j]);
            tests.is_some_and(|t| t[j].is_some() && t[..j].iter().all(Option::is_none))
        };
        let mut dispatch = Dispatch {
            settled: s.cases.iter().map(settled).collect(),
            lazy: (s.inputs.iter().enumerate()).any(|(j, f)| f.traced().is_some() && !reached(j)),
            addresses: addresses
                .iter()
                .map(|(subject, column, rules)| {
                    Address::build(*subject, *column, rules, s.cases.len())
                })
                .collect(),
            residual,
            single: matches!(s.mode, Mode::First | Mode::Route | Mode::Match)
                && !s.outputs.iter().any(|f| f.collect),
            grid: None,
        };
        dispatch.tabulate();
        s.dispatch = Some(Box::new(dispatch));
    }
    pub(super) fn chained(&self, s: &Switch) -> bool {
        let within = |a: Slot, b: Slot| self.slots.ancestors(a).any(|s| s == b);
        let sees = |e: &Expr, own: usize| {
            let mut others = s.outputs.iter().enumerate().filter(|(j, _)| *j != own);
            others.any(|(_, field)| {
                let slot = field.target.slot;
                e.records.is_some()
                    || e.reads_context
                    || e.reads()
                        .any(|r| r == slot || within(r, slot) || within(slot, r))
            })
        };
        let mut cells = s.cases.iter().flat_map(|c| c.values.iter().enumerate());
        cells.any(|(j, e)| e.as_ref().is_some_and(|e| sees(e, j)))
    }
    fn addressed<'v>(
        &self,
        input: Option<&Input>,
        column: usize,
        test: &'v Expr,
    ) -> Option<Vec<(Subject, &'v lane::Test)>> {
        if test.records.is_some() {
            return None;
        }
        let program = test.program.as_ref().ok()?;
        let tests = program.facts.tests.as_ref()?;
        let field = input.and_then(|f| Some((f.slot, f.source.as_ref()?)));
        let locate = |slot: Slot| match field {
            Some((own, e)) if slot == own => {
                let root = e.program.as_ref().ok()?.record;
                let read = e.projection();
                Some(Subject {
                    slot: read.unwrap_or(own),
                    root: root.filter(|_| read.is_some()),
                    input: read.is_none().then_some(column),
                })
            }
            _ => Some(Subject {
                slot,
                root: program.record,
                input: None,
            }),
        };
        (tests.iter())
            .map(|(slot, test)| Some((locate(*slot)?, test)))
            .collect()
    }
}
