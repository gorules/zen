use super::*;
use rust_decimal::{prelude::ToPrimitive, Decimal};

pub(in crate::compiled) struct Dispatch {
    pub addresses: Vec<Address>,
    pub width: usize,
    pub residual: Vec<u64>,
    pub settled: Vec<bool>,
    pub lazy: bool,
}
#[derive(Clone, Copy, PartialEq)]
pub(in crate::compiled) enum Source {
    Slot { slot: Slot, root: Slot },
    Input(usize),
}
pub(in crate::compiled) struct Address {
    pub source: Source,
    pub column: usize,
    pub classes: Classes,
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
    const NULL: usize = 0;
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
    pub fn find(&self, v: &Cell) -> usize {
        match v {
            Cell::Missing | Cell::Null => Self::NULL,
            Cell::Bool(b) => Self::FLAGS + *b as usize,
            Cell::Number(n) => self.rank(self.numbers.binary_search(n)),
            Cell::Owned(Variable::Dynamic(_)) => Self::OPEN,
            v => match v.text() {
                Some(text) => self.texts.get(text).copied().unwrap_or(Self::TEXT),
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
    fn build(source: Source, column: usize, rules: &[Rule], width: usize) -> Self {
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
        let mut untested = vec![!0; width];
        for rule in rules {
            untested[rule.case / 64] &= !(1 << (rule.case % 64))
        }
        let samples = classes.samples();
        let mut marks = vec![Vec::<Mark>::new(); samples.len()];
        for (i, rule) in rules.iter().enumerate() {
            let (word, bit) = (rule.case / 64, 1 << (rule.case % 64));
            let repeated = i > 0 && rules[i - 1].case == rule.case;
            let mut judge = |class: usize| {
                let outcome = samples[class].as_ref().and_then(|v| rule.test.check(v));
                let list: &mut Vec<Mark> = &mut marks[class];
                if list.last().is_none_or(|mark| mark.word != word) {
                    let pass = untested[word];
                    list.push(Mark {
                        word,
                        pass,
                        open: 0,
                    })
                }
                let mark = list.last_mut().expect("mark");
                match outcome {
                    Some(true) if !repeated => mark.pass |= bit,
                    Some(true) => {}
                    Some(false) => mark.pass &= !bit,
                    None => mark.pass &= !bit,
                }
                if outcome.is_none() || outcome == Some(false) && rule.guarded {
                    mark.open |= bit
                }
            };
            if rule.test.listed() && !rule.guarded && !repeated {
                let mut listed = vec![Classes::RECORD, Classes::OPEN];
                rule.test.constants(&mut |v| listed.push(classes.find(&v)));
                listed.sort_unstable();
                listed.dedup();
                listed.into_iter().for_each(judge)
            } else {
                (0..samples.len()).for_each(&mut judge)
            }
        }
        drop(samples);
        Self {
            source,
            column,
            classes,
            untested,
            marks,
        }
    }
}

impl Compiler {
    pub(super) fn optimize(&self, op: &mut Op) {
        let Op::Switch(s) = op else { return };
        self.isolate_outputs(s);
        let sources = s.inputs.iter().filter_map(|f| f.source.as_ref());
        let cells = |c: &'_ Case| c.tests.iter().chain(&c.values).flatten().any(Expr::ordered);
        if s.reference.is_some() || sources.clone().any(Expr::ordered) || s.cases.iter().any(cells)
        {
            return;
        }
        let width = s.cases.len().div_ceil(64);
        let strict = matches!(s.mode, Mode::Fields | Mode::Match);
        let mut addresses: Vec<(Source, usize, Vec<Rule>)> = vec![];
        let mut residual = vec![0; width];
        for (case, c) in s.cases.iter().enumerate() {
            let (mut last, mut open) = (0, false);
            for (column, test) in c.tests.iter().enumerate() {
                let Some(test) = test else { continue };
                let Some(tests) = self.addressed(s.inputs.get(column), column, test) else {
                    open = true;
                    continue;
                };
                for (source, test) in tests {
                    let found = addresses.iter().position(|(key, ..)| *key == source);
                    let index = found.unwrap_or(addresses.len());
                    if found.is_none() {
                        addresses.push((source, column, vec![]))
                    }
                    if strict && index < last {
                        open = true;
                        continue;
                    }
                    last = index;
                    addresses[index].2.push(Rule {
                        case,
                        test,
                        guarded: strict && open,
                    })
                }
            }
            residual[case / 64] |= u64::from(open) << (case % 64)
        }
        if addresses.is_empty() {
            return;
        }
        let constant = |e: &Expr| e.literal(&self.code).is_some();
        let gathers = s.mode == Mode::Collect || s.outputs.iter().any(|f| f.collect);
        let settled = |c: &Case| {
            !matches!(s.mode, Mode::First | Mode::Collect)
                || !gathers && c.values.iter().flatten().all(constant)
        };
        let reached = |j: usize| {
            let tests = s.cases.first().map(|c| &c.tests[..=j]);
            tests.is_some_and(|t| t[j].is_some() && t[..j].iter().all(Option::is_none))
        };
        s.dispatch = Some(Box::new(Dispatch {
            settled: s.cases.iter().map(settled).collect(),
            lazy: (s.inputs.iter().enumerate()).any(|(j, f)| f.traced().is_some() && !reached(j)),
            addresses: addresses
                .iter()
                .map(|(source, column, rules)| Address::build(*source, *column, rules, width))
                .collect(),
            residual,
            width,
        }));
    }
    fn isolate_outputs(&self, s: &mut Switch) {
        let computed = |e: &&Expr| e.literal(&self.code).is_none();
        let mut touched: Vec<_> = s.outputs.iter().map(|f| f.target.slot).collect();
        for e in s
            .cases
            .iter()
            .flat_map(|c| c.values.iter().flatten())
            .filter(computed)
        {
            if e.records.is_some() || e.reads_context {
                return;
            }
            if let (Ok(map), Ok(code)) = (&e.linked, &self.code[e.id.0]) {
                touched.extend(code.reads().filter_map(|d| match d.access {
                    lane::Access::Read(slot) => Some(map[slot]),
                    _ => None,
                }))
            }
        }
        let mut seen = HashMap::default();
        for slot in touched {
            *seen.entry(slot).or_insert(0) += 1
        }
        let within = |a: Slot, b: Slot| self.slots.ancestors(a).any(|s| s == b);
        for field in &mut s.outputs {
            let own = field.target.slot;
            field.exclusive = !field.collect
                && seen.iter().all(|(&slot, &count)| match slot == own {
                    true => count == 1,
                    false => !within(slot, own) && !within(own, slot),
                })
        }
    }
    fn addressed<'v>(
        &'v self,
        input: Option<&Input>,
        column: usize,
        test: &Expr,
    ) -> Option<Vec<(Source, &'v lane::Test)>> {
        if test.records.is_some() {
            return None;
        }
        let map = test.linked.as_ref().ok()?;
        let tests = self.code[test.id.0].as_ref().ok()?.facts.tests.as_ref()?;
        let field = input.and_then(|f| Some((f.slot, f.source.as_ref()?)));
        let locate = |slot: Slot| match field {
            Some((own, e)) if map[slot] == own => {
                let links = e.linked.as_ref().ok()?;
                Some(match e.projection.filter(|_| e.records.is_none()) {
                    Some(slot) => Source::Slot {
                        slot,
                        root: links[Slot::ROOT],
                    },
                    None => Source::Input(column),
                })
            }
            _ => Some(Source::Slot {
                slot: map[slot],
                root: map[Slot::ROOT],
            }),
        };
        (tests.iter())
            .map(|(slot, test)| Some((locate(*slot)?, test)))
            .collect()
    }
}
