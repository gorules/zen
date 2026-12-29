use super::{lane, Case, Cell, Compiler, Expr, HashMap, Input, Mode, Op, Output, Slot, Switch};
use rust_decimal::{prelude::ToPrimitive, Decimal};
use std::collections::BTreeMap;

pub(in crate::compiled) struct Dispatch {
    pub addresses: Vec<Address>,
    pub residual: Vec<u64>,
    settled: Vec<bool>,
    pub lazy: bool,
    single: bool,
    /// What small tables hit for every combination of classes, unless a test
    /// or a cell is left to run.
    grid: Vec<Option<Hits>>,
}
pub(in crate::compiled) type Hits = smallvec::SmallVec<[usize; 1]>;
impl Dispatch {
    const GRID: usize = 4096;

    fn tabulate(&mut self, s: &Switch) {
        let mut size = 1usize;
        for address in &mut self.addresses {
            address.stride = size;
            size = size.saturating_mul(address.marks.len())
        }
        if size.saturating_mul(self.residual.len()) > Self::GRID {
            return;
        }
        let answer = |cell| {
            let place = |a: &Address| cell / a.stride % a.marks.len();
            let (mut hits, mut open) = (Hits::new(), false);
            let class = |i: usize| place(&self.addresses[i]);
            self.decide(s, class, &mut hits, |_, _| open = true);
            Some(hits).filter(|_| !open)
        };
        self.grid = (0..size).map(answer).collect()
    }
    /// Add the cases that a row of these classes hits up to the first with a
    /// test or a cell left to run. From there on, name those it can still hit
    /// and whether they have to be tested.
    pub fn decide(
        &self,
        s: &Switch,
        class: impl Fn(usize) -> usize,
        hits: &mut Hits,
        mut open: impl FnMut(usize, bool),
    ) {
        if !self.grid.is_empty() {
            let all = self.addresses.iter().enumerate();
            let cell = all.fold(0, |cell, (i, a)| cell + class(i) * a.stride);
            if let Some(found) = &self.grid[cell] {
                return found.iter().for_each(|&case| hits.push(case));
            }
        }
        // The address with the fewest cases left leads. Only the first one of a
        // cell rules out whatever it does not pass.
        let all = &self.addresses;
        let first = |&i: &usize| i == 0 || all[i - 1].column != all[i].column;
        let reach = |&i: &usize| all[i].marks[class(i)].len() + all[i].loose.len();
        let lead = (0..all.len()).filter(first).min_by_key(reach);
        let lead = lead.expect("an address");
        let mut direct = true;
        for w in all[lead].words(class(lead)) {
            // A test that may fail holds back the rest of its own cell. Another
            // cell can still rule the case out.
            let (mut live, mut unknown, mut held, mut column) = (!0, self.residual[w], 0, 0);
            for (i, address) in all.iter().enumerate() {
                if std::mem::replace(&mut column, address.column) != address.column {
                    held = 0
                }
                let (pass, failing) = address.at(w, class(i));
                live &= pass | failing | held;
                held |= failing;
                unknown |= failing;
                if live == 0 {
                    break;
                }
            }
            for bit in Bits(live) {
                let case = w * 64 + bit;
                let sure = unknown >> bit & 1 == 0;
                let last = sure && self.settled[case];
                direct &= last;
                match direct {
                    true => hits.push(case),
                    false => open(case, !sure),
                }
                if last && self.single || direct && s.satisfied(hits) {
                    return;
                }
            }
        }
    }
    /// Whether the classes answer all tests of the addresses.
    pub fn exact(&self, class: impl Fn(usize) -> usize) -> bool {
        let sure = |(i, a): (usize, &Address)| a.marks[class(i)].iter().all(|m| m.open == 0);
        self.addresses.iter().enumerate().all(sure)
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
    /// The cases without a test here, and the words which have any.
    untested: Vec<u64>,
    loose: Vec<usize>,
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
    pub fn number(&self, n: &Decimal) -> usize {
        self.rank(match self.integers.as_ref().zip(Output::exact(*n)) {
            Some((list, n)) => list.binary_search(&n),
            None => self.numbers.binary_search(n),
        })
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
    fn at(&self, word: usize, class: usize) -> (u64, u64) {
        let marks = &self.marks[class];
        let near = marks.get(word).filter(|mark| mark.word == word);
        let mark = near.or_else(|| {
            let found = marks.binary_search_by_key(&word, |mark| mark.word);
            found.ok().map(|i| &marks[i])
        });
        mark.map_or((self.untested[word], 0), |mark| (mark.pass, mark.open))
    }
    /// The words with a case that a class can hit.
    fn words(&self, class: usize) -> impl Iterator<Item = usize> + '_ {
        let (marks, loose) = (&self.marks[class], &self.loose);
        let (mut i, mut j) = (0, 0);
        std::iter::from_fn(move || {
            let mark = marks.get(i).map_or(usize::MAX, |mark| mark.word);
            let free = loose.get(j).map_or(usize::MAX, |&word| word);
            let word = mark.min(free);
            i += (mark == word) as usize;
            j += (free == word) as usize;
            Some(word).filter(|&word| word != usize::MAX)
        })
    }
    /// The cases with a test that this class does not pass.
    pub fn failed(&self, class: usize) -> impl Iterator<Item = usize> + '_ {
        let failed = move |w| Bits(!self.at(w, class).0).map(move |bit| w * 64 + bit);
        (0..self.untested.len()).flat_map(failed)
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
            loose: (0..untested.len()).filter(|&w| untested[w] != 0).collect(),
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
            grid: vec![],
        };
        dispatch.tabulate(s);
        s.dispatch = Some(Box::new(dispatch))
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
