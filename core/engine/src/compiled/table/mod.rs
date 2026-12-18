mod cells;
mod collect;
mod dispatch;
mod first;
mod fused;
mod ordered;
mod profile;
mod strict;

use crate::compiled::bound::{Bound, Outs, Scopes};
use crate::compiled::leaf::{Array, Bits, Dict, Literal, Store};
use cells::{Built, Dollar, Held, OutputCells};
pub(crate) use dispatch::Dispatch;
pub(crate) use first::First;
use fused::FusedCells;
use profile::{Empty, Guard, Guards, Resolve};
pub(crate) use profile::{Profile, TableIr};
use smallvec::SmallVec;
use std::borrow::Cow;
use std::rc::Rc;
use std::sync::Arc;
pub(crate) use strict::Picked;
use strict::Strict;
use zen_expression::lane::{
    Binding, CellEnv, CellSet, Column as LaneColumn, LaneProgram, LaneRunner, Term, Values,
};
use zen_expression::{ExpressionKind, Variable};

pub(crate) enum Column {
    Field {
        field: Box<LaneProgram>,
        cells: Box<CellSet>,
        empty: Vec<u64>,
    },
    Plain {
        cells: Vec<(Option<LaneProgram>, Vec<u64>)>,
        empty: Vec<u64>,
        owners: Vec<Option<usize>>,
        optimistic: Vec<u64>,
        field: Option<Box<LaneProgram>>,
    },
}

impl Column {
    fn field(&self) -> Option<&LaneProgram> {
        match self {
            Column::Field { field, .. } => Some(field),
            Column::Plain { field, .. } => field.as_deref(),
        }
    }
}

pub(super) struct Evaluated<'b> {
    direct: Option<LaneColumn<'b>>,
    typed: Option<Array>,
    failed: Vec<bool>,
}

impl Evaluated<'_> {
    fn column(&self) -> Option<LaneColumn<'_>> {
        self.direct
            .or_else(|| self.typed.as_ref().map(Array::column))
    }
}

enum Deferred<'v> {
    Field {
        column: usize,
        reference: Option<Held<'v>>,
        values: Vec<Variable>,
        scopes: Option<Vec<zen_expression::Scope>>,
        memo: Vec<Option<bool>>,
    },
    Plain {
        column: usize,
        memo: Vec<Option<bool>>,
    },
}

#[derive(Clone)]
pub(crate) enum OutSource {
    Literal(Literal),
    Path(Arc<str>),
}

pub(crate) struct RuleOutputs {
    full: Option<LaneProgram>,
    literals: Option<Vec<Literal>>,
    sources: Option<Vec<OutSource>>,
    collect: Option<LaneProgram>,
    paths: Vec<(Arc<str>, bool, usize)>,
    slots: Arc<[usize]>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Num,
    Text,
    Bool,
    Any,
}

impl Kind {
    fn of_literal(literal: &Literal) -> Option<Kind> {
        match literal {
            Literal::Null => None,
            Literal::Num(_) if literal.scaled().is_some() => Some(Kind::Num),
            Literal::Str(_) => Some(Kind::Text),
            Literal::Bool(_) => Some(Kind::Bool),
            _ => Some(Kind::Any),
        }
    }

    fn of_array(array: &Array) -> Option<Kind> {
        match array.store() {
            Store::Scaled { .. } => Some(Kind::Num),
            Store::Text { .. } => Some(Kind::Text),
            Store::Bool(_) => Some(Kind::Bool),
            Store::Dec(_) | Store::Coded { .. } | Store::List { .. } | Store::Date(_) => {
                Some(Kind::Any)
            }
            Store::Any(values) => values
                .iter()
                .any(|v| !matches!(v, Variable::Null))
                .then_some(Kind::Any),
        }
    }

    fn join(a: Option<Kind>, b: Option<Kind>) -> Option<Kind> {
        match (a, b) {
            (None, k) | (k, None) => k,
            (Some(a), Some(b)) if a == b => Some(a),
            _ => Some(Kind::Any),
        }
    }
}

pub(crate) struct Batch {
    rule: usize,
    outputs: Vec<Array>,
}

pub(crate) enum TableOut {
    Leaves(Arc<[usize]>, Vec<Variable>),
    Value(Variable),
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Hit {
    First,
    Collect,
    FirstCollect,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Scalar {
    Num,
    Bool,
    Text,
}

type Keyed<'k, T> = (Cow<'k, [u64]>, Rc<[T]>);
type Found<'k> = (Rc<Dict>, Cow<'k, [u64]>, Cow<'k, [u64]>);

pub(crate) struct Table {
    ordered: Option<Box<ordered::Ordered>>,
    origins: Vec<u32>,
    id: u64,
    profile: Profile,
    fused: Option<FusedCells>,
    positions: Vec<Option<u32>>,
    dispatch: Option<Dispatch>,
    all_paths: Arc<[Arc<str>]>,
    hit: Hit,
    rules: usize,
    words: usize,
    columns: Vec<Column>,
    outputs: Vec<RuleOutputs>,
    collect_columns: Vec<(usize, Arc<str>)>,
    split: Option<Arc<[Arc<str>]>>,
    literal: bool,
    pub stable: bool,
    pub draws: bool,
    strict: Option<Box<Strict>>,
    keys: Vec<Option<Box<str>>>,
    guards: Guards,
}

enum Part {
    Value(usize),
    Child(Built),
}

impl Table {
    fn reachable(mut ir: TableIr) -> (TableIr, Vec<u32>) {
        let all: Vec<u32> = (0..ir.rules.len() as u32).collect();
        if ir.collect || ir.profile.resolve != Resolve::Row || ir.outputs.iter().any(|o| o.collect)
        {
            return (ir, all);
        }
        let ids: Vec<&Arc<str>> = ir
            .inputs
            .iter()
            .map(|i| i.id)
            .chain(ir.outputs.iter().map(|o| o.id))
            .collect();
        let mut seen: std::collections::HashSet<Vec<Option<&Term>>> =
            std::collections::HashSet::with_capacity(ir.rules.len());
        let keep: Vec<bool> = ir
            .rules
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                ir.draws(at) || seen.insert(ids.iter().map(|id| ir.cell(rule, id)).collect())
            })
            .collect();
        let origins = all
            .into_iter()
            .zip(&keep)
            .filter(|(_, kept)| **kept)
            .map(|(at, _)| at)
            .collect();
        let mut kept = keep.iter();
        ir.rules.retain(|_| kept.next().copied().unwrap_or(true));
        let mut kept = keep.iter();
        ir.ids.retain(|_| kept.next().copied().unwrap_or(true));
        (ir, origins)
    }

    pub fn origin(&self, rule: usize) -> u32 {
        self.origins.get(rule).copied().unwrap_or(rule as u32)
    }

    pub fn compile(ir: TableIr) -> Result<Self, String> {
        Self::compile_fields(ir, false)
    }

    fn compile_fields(ir: TableIr, sequential: bool) -> Result<Self, String> {
        let (ir, guards) = ir.resolved(sequential);
        let (ir, origins) = Self::reachable(ir);
        let rules = ir.rules.len();
        let words = rules.div_ceil(64).max(1);
        let strict = ir.profile.strict();
        let bit = |bits: &mut Vec<u64>, rule: usize| bits[rule / 64] |= 1 << (rule % 64);
        let mut columns = Vec::with_capacity(ir.inputs.len());
        let mut ordered = Vec::new();
        let mut plain_sources: Vec<(usize, usize, Term, u64)> = Vec::new();
        for input in ir.inputs.iter() {
            let cells = ir.cells(input.id);
            let empty = Self::empty(&cells, words);
            let field = match strict {
                true => input.field.filter(|f| !f.trim().is_empty()),
                false => input.field,
            };
            let compiled = field.filter(|_| !input.broken()).and_then(|field| {
                let label = ir.field_label(input, field);
                match &input.value {
                    Some(value) => LaneProgram::compile_term(value, label),
                    None => LaneProgram::located(field, ExpressionKind::Standard, label),
                }
                .ok()
                .map(|program| (field, program))
            });
            let broken = field.is_some() && compiled.is_none();
            // A valid cell can lose its local scope when binding the field
            // into the column program. Keep the original receiver in that
            // case. Invalid syntax still faults only on a reached rule.
            let needs_scope = |rule| strict && ir.valid_input(input, rule);
            let labels = ir.labels(input.id);
            let (compiled, rowed) = match input.rowed {
                true => (None, compiled.map(|(_, program)| Box::new(program))),
                false => (compiled, None),
            };
            match compiled {
                Some((_, program)) => {
                    let texts: Vec<Option<&str>> = cells
                        .iter()
                        .map(|cell| cell.and_then(Term::source))
                        .collect();
                    let set = CellSet::compile(&texts, &labels);
                    if strict {
                        if !Bits::none(set.broken())
                            && (0..rules).any(|r| Bits::get(set.broken(), r) && needs_scope(r))
                        {
                            return Err(
                                "policy input requires its original expression scope".into()
                            );
                        }
                        ordered.push(set.ranged());
                    }
                    columns.push(Column::Field {
                        field: Box::new(program),
                        cells: Box::new(set),
                        empty,
                    });
                }
                None => {
                    if strict {
                        ordered.push(false);
                    }
                    let mut distinct: Vec<(&Term, u64, Option<LaneProgram>, Vec<u64>)> = Vec::new();
                    for (rule, cell) in cells.iter().enumerate() {
                        let Some(cell) = *cell else {
                            continue;
                        };
                        let label = labels[rule];
                        match distinct
                            .iter_mut()
                            .find(|(s, l, _, _)| label == 0 && *l == 0 && *s == cell)
                        {
                            Some((_, _, _, bits)) => bit(bits, rule),
                            None => {
                                let mut bits = vec![0u64; words];
                                bit(&mut bits, rule);
                                let program = LaneProgram::compile_term(cell, label)
                                    .ok()
                                    .filter(|_| !broken);
                                if program.is_none() && needs_scope(rule) {
                                    return Err(
                                        "policy input requires its original expression scope"
                                            .into(),
                                    );
                                }
                                distinct.push((cell, label, program, bits));
                            }
                        }
                    }
                    let mut owners = vec![None; rules];
                    let mut optimistic = vec![0u64; words];
                    for (index, (_, _, program, bits)) in distinct.iter().enumerate() {
                        if program.is_none() {
                            continue;
                        }
                        Bits::or(&mut optimistic, bits);
                        for (rule, owner) in owners.iter_mut().enumerate() {
                            if bits[rule / 64] >> (rule % 64) & 1 == 1 {
                                *owner = Some(index);
                            }
                        }
                    }
                    for (cell, (source, label, program, _)) in distinct.iter().enumerate() {
                        if program.is_some() {
                            plain_sources.push((columns.len(), cell, (*source).clone(), *label));
                        }
                    }
                    columns.push(Column::Plain {
                        cells: distinct.into_iter().map(|(_, _, p, b)| (p, b)).collect(),
                        empty,
                        owners,
                        optimistic,
                        field: rowed,
                    });
                }
            }
        }
        let mut table = Self {
            ordered: None,
            origins,
            id: Self::next_id(),
            profile: ir.profile,
            fused: None,
            positions: Vec::new(),
            dispatch: None,
            all_paths: Arc::from([]),
            hit: Hit::First,
            rules,
            words,
            columns,
            outputs: Vec::new(),
            collect_columns: Vec::new(),
            split: None,
            literal: false,
            stable: false,
            draws: false,
            strict: None,
            keys: Vec::new(),
            guards,
        };
        match ir.profile.resolve {
            Resolve::Column => table.strict = Some(Box::new(Strict::compile(&ir, ordered)?)),
            Resolve::Row => table.rows(&ir, &plain_sources)?,
        }
        table.draws = table.programs().iter().any(|p| p.program().draws);
        table.keys = table.referenced_keys();
        Ok(table)
    }

    fn rows(
        &mut self,
        ir: &TableIr,
        plain_sources: &[(usize, usize, Term, u64)],
    ) -> Result<(), String> {
        let rules = self.rules;
        let mut all_paths: Vec<Arc<str>> = Vec::new();
        for output in ir.written() {
            if !all_paths.iter().any(|p| p.as_ref() == output.path) {
                all_paths.push(Arc::from(output.path));
            }
        }
        let mut outputs = Vec::with_capacity(rules);
        let mut memo = OutputCells::default();
        for (index, rule) in ir.rules.iter().enumerate() {
            let mut paths = Vec::new();
            let mut full: Vec<(String, &Term, u64)> = Vec::new();
            let mut collect: Vec<(String, &Term, u64)> = Vec::new();
            let written: Vec<(usize, &profile::OutputIr, &Term)> = ir
                .outputs
                .iter()
                .enumerate()
                .filter(|(_, output)| !output.path.is_empty())
                .filter_map(|(column, output)| {
                    ir.cell(rule, output.id).map(|cell| (column, output, cell))
                })
                .collect();
            let mut checks: Vec<(&Term, u64)> = Vec::new();
            for (at, &(column, output, cell)) in written.iter().enumerate() {
                let shadowed = !output.collect
                    && written[at + 1..].iter().any(|(_, later, _)| {
                        !later.collect && zen_types::path::DotPath::within(output.path, later.path)
                    });
                if shadowed {
                    if memo.cell(cell).1.is_none() {
                        checks.push((cell, ir.label(index, output.id)));
                    }
                    continue;
                }
                let key = format!("o{}", full.len());
                let label = ir.label(index, output.id);
                full.push((key, cell, label));
                if output.collect {
                    collect.push((format!("o{}", collect.len()), cell, label));
                }
                paths.push((Arc::from(output.path), output.collect, column));
            }
            for (cell, label) in checks {
                full.push((format!("o{}", full.len()), cell, label));
            }
            let literals = full
                .iter()
                .map(|(_, cell, _)| memo.cell(cell).0.clone())
                .collect::<Option<Vec<_>>>();
            let sources = match literals {
                Some(_) => None,
                None => full
                    .iter()
                    .map(|(_, cell, _)| memo.cell(cell).1.clone())
                    .collect::<Option<Vec<_>>>(),
            };
            let (full, collect) = match literals {
                Some(_) => (None, None),
                None => (memo.many(&full), memo.many(&collect)),
            };
            outputs.push(RuleOutputs {
                literals,
                sources,
                full,
                collect,
                slots: paths
                    .iter()
                    .map(|(p, _, _): &(Arc<str>, bool, usize)| {
                        all_paths.iter().position(|a| a == p).unwrap_or_default()
                    })
                    .collect(),
                paths,
            });
        }

        let has_collect = ir.outputs.iter().any(|o| o.collect);
        let hit = match (ir.collect, has_collect) {
            (false, true) => Hit::FirstCollect,
            (false, false) => Hit::First,
            (true, _) => Hit::Collect,
        };
        let collect_columns = ir
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| o.collect && !o.path.is_empty())
            .map(|(i, o)| (i, Arc::from(o.path)))
            .collect::<Vec<(usize, Arc<str>)>>();
        let collected: Vec<&Arc<str>> = collect_columns.iter().map(|(_, p)| p).collect();
        let distinct = collected
            .iter()
            .enumerate()
            .all(|(i, p)| !collected[..i].contains(p));
        let scalars: Vec<Arc<str>> = all_paths
            .iter()
            .filter(|p| !collected.contains(p))
            .cloned()
            .collect();
        let disjoint = ir.outputs.iter().all(|o| {
            o.collect || o.path.is_empty() || !collected.iter().any(|c| c.as_ref() == o.path)
        });
        let split = (hit == Hit::FirstCollect && distinct && disjoint).then(|| {
            scalars
                .into_iter()
                .chain(collected.into_iter().cloned())
                .collect()
        });

        let literal = outputs
            .iter()
            .all(|o| o.paths.is_empty() || o.literals.is_some());
        let slots = all_paths.len();
        let mut positions: Vec<Option<u32>> = vec![None; outputs.len() * slots];
        for (rule, rule_outputs) in outputs.iter().enumerate() {
            for (index, &slot) in rule_outputs.slots.iter().enumerate() {
                if slot < slots {
                    positions[rule * slots + slot] = Some(index as u32);
                }
            }
        }
        let clocked = |text: &str| {
            text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .any(|token| {
                    matches!(
                        token,
                        "rand" | "date" | "time" | "d" | "now" | "dateString" | "isToday"
                    )
                })
        };
        self.fused = Self::fused(&self.columns, plain_sources, hit == Hit::First);
        self.stable = ir
            .rules
            .iter()
            .all(|rule| rule.values().all(|cell| !cell.any(&clocked)));
        self.positions = positions;
        self.dispatch = Dispatch::build(&self.columns, rules, self.words);
        self.literal = literal;
        self.split = split;
        self.all_paths = all_paths.into();
        self.hit = hit;
        self.outputs = outputs;
        self.collect_columns = collect_columns;
        Ok(())
    }

    fn empty<T>(cells: &[Option<T>], words: usize) -> Vec<u64> {
        let mut empty = vec![0u64; words];
        for (rule, cell) in cells.iter().enumerate() {
            if cell.is_none() {
                empty[rule / 64] |= 1 << (rule % 64);
            }
        }
        empty
    }

    fn tail(rules: usize) -> u64 {
        match (rules, rules % 64) {
            (0, _) => 0,
            (_, 0) => u64::MAX,
            (_, t) => (1u64 << t) - 1,
        }
    }

    fn opened(rules: usize, words: usize, rows: usize) -> Vec<u64> {
        let mut all = vec![u64::MAX; rows * words];
        all.chunks_exact_mut(words)
            .for_each(|row| row[words - 1] &= Self::tail(rules));
        all
    }

    pub fn open(&self, rows: usize) -> Vec<u64> {
        Self::opened(self.rules, self.words, rows)
    }

    fn sets<'c>(&self, candidates: &'c [u64], rows: usize) -> (Vec<i32>, Vec<&'c [u64]>) {
        let words = self.words;
        let mut seen: ahash::HashMap<&[u64], i32> = ahash::HashMap::default();
        let mut sets: Vec<&[u64]> = Vec::new();
        let codes = (0..rows)
            .map(|row| {
                let key = &candidates[row * words..(row + 1) * words];
                *seen.entry(key).or_insert_with(|| {
                    sets.push(key);
                    (sets.len() - 1) as i32
                })
            })
            .collect();
        (codes, sets)
    }

    pub fn programs(&self) -> Vec<&LaneProgram> {
        let mut programs = Vec::new();
        self.programs_into(&mut programs);
        programs
    }

    pub fn programs_into<'t>(&'t self, programs: &mut impl Extend<&'t LaneProgram>) {
        if self.strict.is_none() {
            programs.extend(self.guards.steps.iter().filter_map(|guard| match guard {
                Guard::Test(program) => Some(program.as_ref()),
                Guard::Bound(_) => None,
            }));
        }
        // Both dialects can read, draw or write inside a unary cell.
        for column in &self.columns {
            programs.extend(column.field());
            match column {
                Column::Field { cells, .. } => programs.extend(cells.programs()),
                Column::Plain { cells, .. } => {
                    programs.extend(cells.iter().filter_map(|(p, _)| p.as_ref()))
                }
            }
        }
        if let Some(strict) = &self.strict {
            programs.extend(strict.cells());
            return;
        }
        for outputs in &self.outputs {
            programs.extend(outputs.full.iter());
            programs.extend(outputs.collect.iter());
        }
    }

    pub fn fills(&self) -> bool {
        self.profile.empty == Empty::Fill
    }

    pub fn paths(&self) -> &Arc<[Arc<str>]> {
        &self.all_paths
    }

    pub fn slot_kind(&self, path: &str) -> Option<Scalar> {
        let slots = self.all_paths.len();
        let slot = self.all_paths.iter().position(|p| p.as_ref() == path)?;
        let rules = self.outputs.len();
        if (0..rules).any(|rule| {
            self.positions[rule * slots + slot].is_some() && self.outputs[rule].literals.is_none()
        }) {
            return None;
        }
        let empty = First {
            rules,
            codes: Vec::new(),
            batches: Vec::new(),
            starts: vec![0],
        };
        match self
            .slot(&empty, slot, slots, &self.positions, &Bits::ones(rules))?
            .0
        {
            Dict::Scaled { .. } => Some(Scalar::Num),
            Dict::Bool(_) => Some(Scalar::Bool),
            Dict::Text { .. } => Some(Scalar::Text),
            Dict::Any(_) => None,
        }
    }

    pub fn output_paths(&self) -> Arc<[Arc<str>]> {
        match &self.split {
            Some(split) if !self.first_hit() => split.clone(),
            _ => self.all_paths.clone(),
        }
    }

    pub fn value(&self, out: TableOut) -> Variable {
        match out {
            TableOut::Value(v) => v,
            TableOut::Leaves(slots, values) => {
                let object = Variable::empty_object();
                for (&slot, value) in slots.iter().zip(values) {
                    if let Some(path) = self.all_paths.get(slot) {
                        object.dot_insert(path, value);
                    }
                }
                object
            }
        }
    }

    fn field_column<'b>(
        runner: &mut LaneRunner,
        bound: &'b Bound,
        field: &LaneProgram,
        failed: &mut [bool],
    ) -> (Option<LaneColumn<'b>>, Option<Array>) {
        let direct = field.path().and_then(|path| match (bound.bind)(path) {
            Binding::Column(index) => bound.columns.get(index).map(|(_, c)| *c),
            Binding::Absent => Some(LaneColumn::new(Values::Any(&[]))),
            Binding::Row => None,
        });
        match direct {
            Some(column) => (Some(column), None),
            None => {
                let mut outs = Outs::take();
                bound.export(runner, field, None, &mut outs, |row, _, _| {
                    if let Some(f) = failed.get_mut(row) {
                        *f = true;
                    }
                });
                (None, outs.first_mut().map(Array::from_output))
            }
        }
    }

    fn evaluated<'b>(
        &self,
        runner: &mut LaneRunner,
        bound: &'b Bound,
    ) -> Vec<Option<Evaluated<'b>>> {
        let rows = bound.rows();
        let mut evaluated: Vec<Option<Evaluated<'b>>> = self.columns.iter().map(|_| None).collect();
        let mut chained = Vec::new();
        for (index, column) in self.columns.iter().enumerate() {
            let Some(field) = column.field() else {
                continue;
            };
            if Self::chained(field) {
                chained.push(index);
                continue;
            }
            let mut failed = vec![false; rows];
            let (direct, typed) = Self::field_column(runner, bound, field, &mut failed);
            evaluated[index] = Some(Evaluated {
                direct,
                typed,
                failed,
            });
        }
        let (before, after) = self.guards.steps.split_at(self.guards.before_fields);
        self.evaluate_guards(runner, bound, before, &mut evaluated);
        for index in chained {
            let Some(field) = self.columns[index].field() else {
                continue;
            };
            let mut failed = vec![false; rows];
            let typed = {
                let over = self.over(bound, &evaluated);
                let mut outs = Outs::take();
                over.export(runner, field, None, &mut outs, |row, _, _| {
                    if let Some(f) = failed.get_mut(row) {
                        *f = true;
                    }
                });
                outs.first_mut().map(Array::from_output)
            };
            evaluated[index] = Some(Evaluated {
                direct: None,
                typed,
                failed,
            });
        }
        self.evaluate_guards(runner, bound, after, &mut evaluated);
        evaluated
    }

    fn evaluate_guards<'b>(
        &self,
        runner: &mut LaneRunner,
        bound: &'b Bound,
        steps: &[Guard],
        evaluated: &mut Vec<Option<Evaluated<'b>>>,
    ) {
        let rows = bound.rows();
        for step in steps {
            let bits = match step {
                Guard::Test(program) if !Self::chained(program) => {
                    Self::truth_bits(runner, bound, program, None)
                }
                Guard::Test(program) => {
                    let over = self.over(bound, evaluated);
                    Self::truth_bits(runner, &over, program, None)
                }
                Guard::Bound(at) => {
                    let mut bits = Bits::ones(rows);
                    if let Some(value) = &evaluated[*at] {
                        for (row, &failed) in value.failed.iter().enumerate() {
                            if failed {
                                Bits::set(&mut bits, row, false);
                            }
                        }
                    } else {
                        bits.fill(0);
                    }
                    bits
                }
            };
            evaluated.push(Some(Evaluated {
                direct: None,
                typed: Some(Array::parts(Store::Bool(bits), None, rows)),
                failed: Vec::new(),
            }));
        }
    }

    fn chained(field: &LaneProgram) -> bool {
        field
            .program()
            .reads()
            .any(|key| Term::field_at(key).is_some())
    }

    fn referenced_keys(&self) -> Vec<Option<Box<str>>> {
        let mut keys: Vec<Option<Box<str>>> =
            vec![None; self.columns.len() + self.guards.steps.len()];
        for program in self.programs() {
            for key in program.program().reads() {
                if let Some(slot) = Term::field_at(key).and_then(|at| keys.get_mut(at)) {
                    *slot = Some(key.into());
                }
            }
        }
        match keys.iter().any(Option::is_some) {
            true => keys,
            false => Vec::new(),
        }
    }

    fn over<'x>(&'x self, bound: &'x Bound, evaluated: &'x [Option<Evaluated>]) -> Bound<'x> {
        let mut columns = bound.columns.over();
        let mut slots: Vec<Option<usize>> = vec![None; evaluated.len()];
        for ((slot, value), key) in slots.iter_mut().zip(evaluated).zip(&self.keys) {
            if let (Some(key), Some(column)) = (key, value.as_ref().and_then(Evaluated::column)) {
                *slot = Some(columns.len());
                columns = columns.column(key, column);
            }
        }
        Bound {
            context: bound.context.clone(),
            scopes: Scopes::Borrowed(bound.scopes()),
            columns,
            probe: bound.probe.clone(),
            bind: Box::new(move |key: &str| match Term::field_at(key) {
                Some(at) => slots
                    .get(at)
                    .copied()
                    .flatten()
                    .map_or(Binding::Absent, Binding::Column),
                None => (bound.bind)(key),
            }),
        }
    }

    fn evaluating<R>(
        &self,
        runner: &mut LaneRunner,
        bound: &Bound,
        run: impl FnOnce(&mut LaneRunner, &Bound, &[Option<Evaluated>]) -> R,
    ) -> R {
        let evaluated = self.evaluated(runner, bound);
        match self.keys.is_empty() {
            true => run(runner, bound, &evaluated),
            false => run(runner, &self.over(bound, &evaluated), &evaluated),
        }
    }

    fn candidates<'v>(
        &self,
        runner: &mut LaneRunner,
        bound: &Bound,
        lazy: bool,
        evaluated: &'v [Option<Evaluated>],
    ) -> (Vec<u64>, Vec<Deferred<'v>>) {
        if let Some(dispatch) = &self.dispatch {
            return (self.dispatched(dispatch, bound, evaluated), Vec::new());
        }
        let (rows, words) = (bound.rows(), self.words);
        let scopes = bound.scopes();
        let mut all = self.open(rows);
        let mut bits = Vec::new();
        let mut deferred = Vec::new();
        let fused = self.fused_truths(runner, bound);
        for (index, column) in self.columns.iter().enumerate() {
            match column {
                Column::Field {
                    field,
                    cells,
                    empty,
                } => {
                    let Some(value) = evaluated[index].as_ref() else {
                        continue;
                    };
                    let (direct, typed, failed) = (value.direct, &value.typed, &value.failed);
                    let column = value.column();
                    if let (Some(truths), Some(view), true) = (&fused, direct, self.fuses(index)) {
                        cells.indexed_column(&view, rows, &mut bits, &bound.context);
                        for other in 0..cells.others() {
                            let (Some((_, rules)), Some(truth)) = (
                                cells.other(other),
                                self.fused_at(index, other).and_then(|at| truths.get(at)),
                            ) else {
                                continue;
                            };
                            Self::spread_rules(&mut bits, words, truth, rules, rows);
                        }
                        Bits::and(&mut all, &bits);
                        continue;
                    }
                    let values = |_: &Option<Array>| -> Vec<Variable> {
                        (0..rows)
                            .map(|row| column.map_or(Variable::Null, |c| c.variable(row)))
                            .collect()
                    };
                    let path = direct.and(field.path());
                    let referenced = match (path, typed) {
                        (Some(path), _) => Some(Dollar::Path(path)),
                        (None, Some(array)) => Some(Dollar::Column(array.column())),
                        (None, None) => None,
                    }
                    .filter(|dollar| Self::referenced(bound, cells, *dollar));
                    let peeled = cells.others() > 0
                        && cells.peelable()
                        && column.is_some_and(|column| {
                            Self::peeled(runner, &bound.context, cells, &column, rows, &mut bits)
                        });
                    match (
                        lazy && !peeled,
                        cells.others() > 0 && !peeled,
                        column,
                        referenced,
                    ) {
                        _ if peeled => {}
                        (_, false, Some(column), _) => {
                            cells.indexed_column(&column, rows, &mut bits, &bound.context)
                        }
                        (true, true, Some(column), _) => {
                            cells.evaluate_indexed_column(&column, rows, &mut bits, &bound.context)
                        }
                        (false, true, Some(column), Some(reference)) => {
                            cells.indexed_column(&column, rows, &mut bits, &bound.context);
                            for other in 0..cells.others() {
                                let Some((_, rules)) = cells.other(other) else {
                                    continue;
                                };
                                let subset: Vec<usize> = (0..rows)
                                    .filter(|&row| {
                                        all[row * words..(row + 1) * words]
                                            .iter()
                                            .zip(rules)
                                            .any(|(a, r)| a & r != 0)
                                    })
                                    .collect();
                                Self::referenced_truths(
                                    runner,
                                    bound,
                                    cells,
                                    other,
                                    reference,
                                    &subset,
                                    |row, pass| {
                                        if pass {
                                            Bits::or(
                                                &mut bits[row * words..(row + 1) * words],
                                                rules,
                                            );
                                        }
                                    },
                                );
                            }
                        }
                        _ => {
                            let env = CellEnv {
                                context: &bound.context,
                                scopes,
                                columns: &bound.columns,
                                bind: &*bound.bind,
                            };
                            cells.evaluate_within(
                                runner,
                                &values(typed),
                                &env,
                                Some(&all),
                                &mut bits,
                            )
                        }
                    }
                    Bits::and(&mut all, &bits);
                    for row in (0..rows).filter(|&row| failed[row]) {
                        Bits::and(&mut all[row * words..(row + 1) * words], empty);
                    }
                    if lazy && cells.others() > 0 && !peeled {
                        let values = match referenced {
                            Some(_) => Vec::new(),
                            None => values(typed),
                        };
                        let reference = match (referenced.is_some(), path) {
                            (false, _) => None,
                            (true, Some(path)) => Some(Held::Path(path.to_string())),
                            (true, None) => {
                                typed.as_ref().map(|array| Held::Column(array.column()))
                            }
                        };
                        deferred.push(Deferred::Field {
                            column: index,
                            reference,
                            values,
                            scopes: None,
                            memo: vec![None; rows * cells.others()],
                        });
                    }
                }
                Column::Plain { cells, empty, .. } if fused.is_some() && self.fuses(index) => {
                    let truths = fused.as_ref();
                    let mut passing = match words {
                        1 => vec![empty[0]; rows],
                        _ => {
                            let mut passing = vec![0u64; rows * words];
                            passing
                                .chunks_exact_mut(words)
                                .for_each(|row| row.copy_from_slice(empty));
                            passing
                        }
                    };
                    for (cell, (_, rules)) in cells.iter().enumerate() {
                        let found = self
                            .fused_at(index, cell)
                            .and_then(|at| truths.and_then(|t| t.get(at)));
                        let Some(truth) = found else {
                            continue;
                        };
                        Self::spread_rules(&mut passing, words, truth, rules, rows);
                    }
                    Bits::and(&mut all, &passing);
                }
                Column::Plain {
                    cells,
                    empty,
                    optimistic,
                    ..
                } if lazy => {
                    for row in 0..rows {
                        all[row * words..(row + 1) * words]
                            .iter_mut()
                            .zip(empty.iter().zip(optimistic))
                            .for_each(|(a, (e, o))| *a &= e | o);
                    }
                    deferred.push(Deferred::Plain {
                        column: index,
                        memo: vec![None; rows * cells.len()],
                    });
                }
                Column::Plain { cells, empty, .. } => {
                    let mut passing = vec![0u64; rows * words];
                    for row in 0..rows {
                        passing[row * words..(row + 1) * words].copy_from_slice(empty);
                    }
                    for (program, rules) in cells {
                        let Some(program) = program else {
                            continue;
                        };
                        let subset: Vec<usize> = (0..rows)
                            .filter(|&row| {
                                all[row * words..(row + 1) * words]
                                    .iter()
                                    .zip(rules)
                                    .any(|(a, r)| a & r != 0)
                            })
                            .collect();
                        if subset.is_empty() {
                            continue;
                        }
                        let within = (subset.len() < rows).then_some(subset.as_slice());
                        Self::truths(runner, bound, program, within, |row, pass| {
                            if pass {
                                Bits::or(&mut passing[row * words..(row + 1) * words], rules);
                            }
                        });
                    }
                    Bits::and(&mut all, &passing);
                }
            }
            if let (Column::Plain { empty, .. }, Some(value)) = (column, &evaluated[index]) {
                for row in (0..rows).filter(|&row| value.failed[row]) {
                    Bits::and(&mut all[row * words..(row + 1) * words], empty);
                }
            }
        }
        (all, deferred)
    }

    pub(crate) fn record_hits(
        &self,
        bound: &Bound,
        candidates: &[u64],
        first: Option<&First>,
        exact: bool,
        dropped: &[(usize, usize)],
    ) {
        let Some(probe) = &bound.probe else {
            return;
        };
        if !exact {
            probe.record_hits(None);
            return;
        }
        let words = self.words;
        let hits = candidates
            .chunks_exact(words)
            .enumerate()
            .map(|(row, bits)| {
                let from = match first {
                    None => 0,
                    Some(first) => match first.chosen(row) {
                        None => return SmallVec::new(),
                        Some(chosen) => chosen,
                    },
                };
                let mut out: SmallVec<[u32; 4]> = SmallVec::new();
                if first.is_some() {
                    out.push(self.origin(from));
                }
                out.extend(
                    Bits::rows(bits)
                        .filter(|&rule| match first {
                            None => true,
                            Some(_) => rule > from,
                        })
                        .filter(|&rule| !dropped.contains(&(row, rule)))
                        .map(|rule| self.origin(rule)),
                );
                out
            })
            .collect();
        probe.record_hits(Some(hits));
    }

    const FUSED: usize = 64;
    const THAWS: usize = 4096;

    fn next_id() -> u64 {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    }

    fn peeled(
        runner: &mut LaneRunner,
        context: &zen_expression::context::EvaluationContext,
        cells: &CellSet,
        column: &LaneColumn,
        rows: usize,
        out: &mut Vec<u64>,
    ) -> bool {
        let mut index: Vec<u32> = Vec::with_capacity(rows);
        let mut values: Vec<Variable> = Vec::new();
        let limit = rows / 2;
        let text = matches!(
            column.values,
            Values::Text { .. } | Values::Utf8 { .. } | Values::Strs(_)
        );
        match text {
            true => {
                let mut seen: ahash::HashMap<&[u8], u32> = ahash::HashMap::default();
                let mut null: Option<u32> = None;
                for row in 0..rows {
                    let at = match column.valid(row).then(|| column.bytes(row)).flatten() {
                        Some(bytes) => match seen.get(bytes) {
                            Some(at) => *at,
                            None => {
                                let at = values.len() as u32;
                                values.push(
                                    std::str::from_utf8(bytes)
                                        .map_or(Variable::Null, |t| Variable::String(t.into())),
                                );
                                seen.insert(bytes, at);
                                at
                            }
                        },
                        None => *null.get_or_insert_with(|| {
                            values.push(Variable::Null);
                            (values.len() - 1) as u32
                        }),
                    };
                    if values.len() > limit {
                        return false;
                    }
                    index.push(at);
                }
            }
            false => {
                let mut seen: Vec<Variable> = Vec::new();
                for row in 0..rows {
                    let value = column.variable(row);
                    if !matches!(
                        value,
                        Variable::Null
                            | Variable::Bool(_)
                            | Variable::Number(_)
                            | Variable::String(_)
                    ) {
                        return false;
                    }
                    let same = |a: &Variable, b: &Variable| match (a, b) {
                        (Variable::Number(x), Variable::Number(y)) => {
                            x.serialize() == y.serialize()
                        }
                        (x, y) => std::mem::discriminant(x) == std::mem::discriminant(y) && x == y,
                    };
                    let at = match seen.iter().position(|v| same(v, &value)) {
                        Some(at) => at,
                        None => {
                            seen.push(value);
                            seen.len() - 1
                        }
                    };
                    if seen.len() > limit.min(64) {
                        return false;
                    }
                    index.push(at as u32);
                }
                values = seen;
            }
        }
        let words = cells.words();
        let scopes = Bound::blank(values.len());
        let columns = zen_expression::lane::Columns::new(values.len());
        let env = CellEnv {
            context,
            scopes: scopes.slice(),
            columns: &columns,
            bind: &|_| Binding::Row,
        };
        let mut distinct = Vec::new();
        cells.evaluate_within(runner, &values, &env, None, &mut distinct);
        out.clear();
        out.reserve(rows * words);
        for at in &index {
            let at = *at as usize * words;
            out.extend_from_slice(&distinct[at..at + words]);
        }
        true
    }

    fn verify(
        &self,
        runner: &mut LaneRunner,
        bound: &Bound,
        deferred: &mut [Deferred<'_>],
        rule: usize,
        lanes: &mut Vec<usize>,
    ) {
        for entry in deferred.iter_mut() {
            if lanes.is_empty() {
                return;
            }
            match entry {
                Deferred::Field {
                    column,
                    reference,
                    values,
                    scopes,
                    memo,
                } => {
                    let Some(Column::Field { cells, .. }) = self.columns.get(*column) else {
                        continue;
                    };
                    let Some(other) = cells.owner(rule) else {
                        continue;
                    };
                    let stride = cells.others();
                    let unknown: Vec<usize> = lanes
                        .iter()
                        .copied()
                        .filter(|&row| memo[row * stride + other].is_none())
                        .collect();
                    match (unknown.is_empty(), reference) {
                        (true, _) => {}
                        (false, Some(reference)) => Self::referenced_truths(
                            runner,
                            bound,
                            cells,
                            other,
                            reference.dollar(),
                            &unknown,
                            |row, pass| memo[row * stride + other] = Some(pass),
                        ),
                        (false, None) => {
                            let env = CellEnv {
                                context: &bound.context,
                                scopes: bound.scopes(),
                                columns: &bound.columns,
                                bind: &*bound.bind,
                            };
                            let scopes =
                                scopes.get_or_insert_with(|| CellSet::scopes(values, &env));
                            cells.test(runner, other, scopes, &env, &unknown, |row, pass| {
                                memo[row * stride + other] = Some(pass == Some(true))
                            });
                        }
                    }
                    lanes.retain(|&row| memo[row * stride + other] == Some(true));
                }
                Deferred::Plain { column, memo } => {
                    let Some(Column::Plain { cells, owners, .. }) = self.columns.get(*column)
                    else {
                        continue;
                    };
                    let Some(cell) = owners.get(rule).copied().flatten() else {
                        continue;
                    };
                    let Some((Some(program), _)) = cells.get(cell) else {
                        continue;
                    };
                    let stride = cells.len();
                    let unknown: Vec<usize> = lanes
                        .iter()
                        .copied()
                        .filter(|&row| memo[row * stride + cell].is_none())
                        .collect();
                    if !unknown.is_empty() {
                        let within = (unknown.len() < bound.rows()).then_some(unknown.as_slice());
                        Self::truths(runner, bound, program, within, |row, pass| {
                            memo[row * stride + cell] = Some(pass)
                        });
                    }
                    lanes.retain(|&row| memo[row * stride + cell] == Some(true));
                }
            }
        }
    }

    fn chosen_values(&self, first: &First, row: usize, rule: usize) -> Vec<Variable> {
        let outputs = &self.outputs[rule];
        match (
            first.codes.get(row).and_then(|&code| first.computed(code)),
            &outputs.literals,
        ) {
            (Some(_), _) => (0..outputs.paths.len())
                .map(|index| first.value(row, index))
                .collect(),
            (None, Some(literals)) => literals.iter().map(Literal::variable).collect(),
            (None, None) => Vec::new(),
        }
    }

    pub fn evaluate(&self, runner: &mut LaneRunner, bound: &Bound) -> Vec<TableOut> {
        if let Some(table) = &self.ordered {
            return self.walk(table, bound);
        }
        let rows = bound.rows();
        match self.hit {
            Hit::First => {
                let first = self.first(runner, bound);
                (0..rows)
                    .map(|row| match first.chosen(row) {
                        None => TableOut::Value(Variable::Null),
                        Some(rule) => TableOut::Leaves(
                            self.outputs[rule].slots.clone(),
                            self.chosen_values(&first, row, rule),
                        ),
                    })
                    .collect()
            }
            Hit::Collect => self.evaluating(runner, bound, |runner, bound, evaluated| {
                let words = self.words;
                let (candidates, _) = self.candidates(runner, bound, false, evaluated);
                let mut hits: Option<Vec<SmallVec<[u32; 4]>>> =
                    bound.probe.as_ref().map(|_| vec![SmallVec::new(); rows]);
                let mut hit = |lane: usize, rule: usize| {
                    if let Some(hits) = hits.as_mut().and_then(|hits| hits.get_mut(lane)) {
                        hits.push(self.origin(rule));
                    }
                };
                let mut result: Vec<Vec<Variable>> = vec![Vec::new(); rows];
                let mut any = vec![0u64; words];
                candidates
                    .chunks_exact(words)
                    .for_each(|row| Bits::or(&mut any, row));
                for rule in Bits::rows(&any) {
                    let lanes: Vec<usize> = (0..rows)
                        .filter(|&r| Bits::get(&candidates[r * words..(r + 1) * words], rule))
                        .collect();
                    if lanes.is_empty() {
                        continue;
                    }
                    let outputs = &self.outputs[rule];
                    match (outputs.paths.is_empty(), &outputs.literals) {
                        (true, _) => lanes.iter().for_each(|&l| {
                            result[l].push(Variable::empty_object());
                            hit(l, rule);
                        }),
                        (false, Some(literals)) => {
                            let values: Vec<Variable> =
                                literals.iter().map(Literal::variable).collect();
                            let template =
                                self.built(self.builder(rule, None).as_ref(), rule, None, &values);
                            lanes.iter().for_each(|&l| {
                                result[l].push(template.deep_clone());
                                hit(l, rule);
                            });
                        }
                        (false, None) => {
                            let builder = self.builder(rule, None);
                            Self::run_rule(
                                runner,
                                outputs.full.as_ref(),
                                bound,
                                &lanes,
                                &mut |lane, values| {
                                    if let Some(values) = values {
                                        result[lane].push(self.built(
                                            builder.as_ref(),
                                            rule,
                                            None,
                                            &values,
                                        ));
                                        hit(lane, rule);
                                    }
                                },
                            )
                        }
                    }
                }
                if let (Some(probe), Some(hits)) = (&bound.probe, hits) {
                    probe.record_hits(Some(hits));
                }
                result
                    .into_iter()
                    .map(|items| TableOut::Value(Variable::from_array(items)))
                    .collect()
            }),
            Hit::FirstCollect => self.evaluating(runner, bound, |runner, bound, evaluated| {
                let (candidates, deferred) = self.candidates(runner, bound, false, evaluated);
                let exact = deferred.is_empty();
                let first = self.choose(runner, bound, &candidates, deferred);
                let (mut collected, dropped) =
                    self.gather(runner, bound, &first, &candidates, &self.targets());
                self.record_hits(bound, &candidates, Some(&first), exact, &dropped);
                (0..rows)
                    .map(|row| {
                        let Some(rule) = first.chosen(row) else {
                            return TableOut::Value(Variable::Null);
                        };
                        let output = self.built(
                            self.builder(rule, Some(false)).as_ref(),
                            rule,
                            Some(false),
                            &self.chosen_values(&first, row, rule),
                        );
                        for (lists, (_, path)) in collected.iter_mut().zip(&self.collect_columns) {
                            output.dot_insert(
                                path,
                                Variable::from_array(std::mem::take(&mut lists[row])),
                            );
                        }
                        TableOut::Value(output)
                    })
                    .collect()
            }),
        }
    }
}
