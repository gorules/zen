use crate::context::EvaluationContext;
use crate::lane::date::Date;
use crate::lane::{Binding, Column, Columns, LaneProgram, LaneRunner, Values};
use crate::lane::{Bits, Scaled, ShortKey};
use crate::lexer::{ComparisonOperator, Lexer, LogicalOperator, Operator};
use crate::parser::{Node, Parser};
use crate::scope::Scope;
use crate::variable::Variable;
use crate::ExpressionKind;
use ahash::HashMap;
use bumpalo::Bump;
use chrono_tz::Tz;
use rust_decimal::Decimal;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Num(Decimal),
    Str(Arc<str>),
    Bool(bool),
    Null,
}

impl Key {
    fn literal(node: &Node) -> Option<Key> {
        match node {
            Node::Number(n) => Some(Key::Num(n.normalize())),
            Node::String(s) => Some(Key::Str(Arc::from(*s))),
            Node::Bool(b) => Some(Key::Bool(*b)),
            Node::Null => Some(Key::Null),
            _ => None,
        }
    }
}

enum Shape {
    Equal(Vec<Key>),
    Range(Vec<Decimal>),
    Other,
}

impl Shape {
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn classify(node: &Node) -> Shape {
        if let Some(keys) = Self::equalities(node) {
            return Shape::Equal(keys);
        }
        match node {
            Node::Binary {
                left: Node::Identifier("$"),
                operator:
                    Operator::Comparison(
                        ComparisonOperator::LessThan
                        | ComparisonOperator::LessThanOrEqual
                        | ComparisonOperator::GreaterThan
                        | ComparisonOperator::GreaterThanOrEqual,
                    ),
                right: Node::Number(k),
            } => Shape::Range(vec![*k]),
            Node::Binary {
                left: Node::Identifier("$"),
                operator: Operator::Comparison(ComparisonOperator::In),
                right:
                    Node::Interval {
                        left: Node::Number(a),
                        right: Node::Number(b),
                        ..
                    },
            } => Shape::Range(vec![*a, *b]),
            Node::Binary {
                left,
                operator: Operator::Logical(LogicalOperator::And | LogicalOperator::Or),
                right,
            } => match (Self::classify(left), Self::classify(right)) {
                (Shape::Range(mut a), Shape::Range(b)) => {
                    a.extend(b);
                    Shape::Range(a)
                }
                _ => Shape::Other,
            },
            Node::Parenthesized(inner) => match Self::classify(inner) {
                range @ Shape::Range(_) => range,
                _ => Shape::Other,
            },
            _ => Shape::Other,
        }
    }

    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn equalities(node: &Node) -> Option<Vec<Key>> {
        match node {
            Node::Binary {
                left: Node::Identifier("$"),
                operator: Operator::Comparison(ComparisonOperator::Equal),
                right,
            } => Key::literal(right).map(|k| vec![k]),
            Node::Binary {
                left,
                operator: Operator::Logical(LogicalOperator::Or),
                right,
            } => {
                let mut keys = Self::equalities(left)?;
                keys.extend(Self::equalities(right)?);
                Some(keys)
            }
            Node::Parenthesized(inner) => Self::equalities(inner),
            _ => None,
        }
    }
}

struct Other {
    program: LaneProgram,
    rules: Vec<u64>,
}

pub struct CellEnv<'a> {
    pub context: &'a EvaluationContext,
    pub scopes: &'a [Scope],
    pub columns: &'a Columns<'a>,
    pub bind: &'a dyn Fn(&str) -> Binding,
}

struct Scaling {
    mult: i64,
    bounds: Vec<i64>,
}

#[derive(Clone)]
pub struct Pieces {
    pub bits: Vec<Vec<u64>>,
    null: u32,
    truth: [u32; 2],
    keys: Vec<(u64, Box<[u8]>, u32)>,
    many: HashMap<Box<[u8]>, u32>,
    regions: Vec<u32>,
    other: u32,
    pub failed: u32,
}

impl Pieces {
    const FEW: usize = 16;

    fn intern(bits: &mut Vec<Vec<u64>>, piece: Vec<u64>) -> u32 {
        match bits.iter().position(|b| *b == piece) {
            Some(at) => at as u32,
            None => {
                bits.push(piece);
                (bits.len() - 1) as u32
            }
        }
    }

    #[inline]
    fn text(&self, data: &[u8], lo: usize, hi: usize) -> u32 {
        let len = hi.wrapping_sub(lo);
        let found = match self.many.is_empty() {
            true => {
                let word = ShortKey::at(data, lo, len);
                self.keys
                    .iter()
                    .find(|(w, key, _)| {
                        *w == word
                            && key.len() == len
                            && (len <= 8 || data.get(lo..hi) == Some(key))
                    })
                    .map(|(_, _, piece)| *piece)
            }
            false => data.get(lo..hi).and_then(|key| self.many.get(key)).copied(),
        };
        found.unwrap_or(self.other)
    }

    pub fn len(&self) -> usize {
        self.bits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }
}

pub struct CellSet {
    rules: usize,
    words: usize,
    pieces: Pieces,
    overlapping: bool,
    scaled: Option<(u32, Vec<i128>)>,
    bounds: Vec<Decimal>,
    others: Vec<Other>,
    owners: Vec<Option<usize>>,
    optimistic: Vec<u64>,
    broken: Vec<u64>,
    ranged: bool,
}

impl CellSet {
    fn scaled_bounds(bounds: &[Decimal]) -> Option<(u32, Vec<i128>)> {
        let scale = bounds.iter().map(Decimal::scale).max().unwrap_or(0);
        if scale > 18 {
            return None;
        }
        bounds
            .iter()
            .map(|b| {
                b.mantissa()
                    .checked_mul(10i128.checked_pow(scale - b.scale())?)
            })
            .collect::<Option<Vec<_>>>()
            .map(|v| (scale, v))
    }

    fn scaling(&self, scale: u8) -> Option<Scaling> {
        // Even a zero bound can compare differently after an input
        // mantissa is truncated to the largest representable scale.
        if u32::from(scale) > Decimal::MAX_SCALE {
            return None;
        }
        let (target, bounds) = self.scaled.as_ref()?;
        let (mult, lift) = match (scale as u32).checked_sub(*target) {
            None => (10i64.checked_pow(target - scale as u32)?, 1i128),
            Some(up) => (1, 10i128.checked_pow(up)?),
        };
        let bounds = bounds
            .iter()
            .map(|b| b.checked_mul(lift).and_then(|b| i64::try_from(b).ok()))
            .collect::<Option<Vec<_>>>()?;
        Some(Scaling { mult, bounds })
    }

    #[inline]
    fn scaled_region(
        &self,
        cached: &mut smallvec::SmallVec<[Option<Option<Scaling>>; 20]>,
        (mant, scale): (i64, u8),
    ) -> Option<usize> {
        let at = scale as usize;
        if cached.len() <= at {
            cached.resize_with(at + 1, || None);
        }
        let scaling = cached[at]
            .get_or_insert_with(|| self.scaling(scale))
            .as_ref()?;
        Some(Self::region_of(
            &scaling.bounds,
            mant.checked_mul(scaling.mult)?,
        ))
    }

    #[inline]
    fn region_of(bounds: &[i64], value: i64) -> usize {
        match bounds.len() <= 16 {
            true => {
                let (mut below, mut equal) = (0usize, false);
                for bound in bounds {
                    below += usize::from(*bound < value);
                    equal |= *bound == value;
                }
                below * 2 + usize::from(equal)
            }
            false => match bounds.binary_search(&value) {
                Ok(i) => i * 2 + 1,
                Err(i) => i * 2,
            },
        }
    }

    fn set(bits: &mut [u64], rule: usize) {
        bits[rule / 64] |= 1 << (rule % 64);
    }

    pub fn compile(cells: &[Option<&str>], labels: &[u64]) -> Self {
        let rules = cells.len();
        let words = rules.div_ceil(64).max(1);
        let mut always = vec![0u64; words];
        let mut equal: HashMap<Key, Vec<u64>> = HashMap::default();
        let mut ranges: Vec<(Arc<str>, Vec<usize>)> = Vec::new();
        let mut others: Vec<(Arc<str>, u64, Vec<usize>)> = Vec::new();
        let mut bounds: Vec<Decimal> = Vec::new();

        for (rule, cell) in cells.iter().enumerate() {
            let source = match cell.map(str::trim) {
                None | Some("") => {
                    Self::set(&mut always, rule);
                    continue;
                }
                Some(s) => s,
            };
            let bump = Bump::new();
            let mut lexer = Lexer::new();
            let shape = match lexer.tokenize(&bump, source).ok().and_then(|tokens| {
                Parser::try_new(&tokens, &bump)
                    .ok()
                    .map(|p| p.unary().parse())
            }) {
                Some(parsed) if parsed.error().is_ok() => Shape::classify(parsed.root),
                _ => Shape::Other,
            };
            match shape {
                Shape::Equal(keys) => {
                    for key in keys {
                        let bits = equal.entry(key).or_insert_with(|| vec![0u64; words]);
                        Self::set(bits, rule);
                    }
                }
                Shape::Range(points) => {
                    bounds.extend(points);
                    match ranges.iter_mut().find(|(s, _)| s.as_ref() == source) {
                        Some((_, r)) => r.push(rule),
                        None => ranges.push((Arc::from(source), vec![rule])),
                    }
                }
                Shape::Other => {
                    let label = labels.get(rule).copied().unwrap_or(0);
                    match others
                        .iter_mut()
                        .find(|(s, l, _)| label == 0 && *l == 0 && s.as_ref() == source)
                    {
                        Some((_, _, r)) => r.push(rule),
                        None => others.push((Arc::from(source), label, vec![rule])),
                    }
                }
            }
        }

        let mut nums: Vec<(Decimal, Vec<u64>)> = Vec::new();
        let mut bits: Vec<Vec<u64>> = Vec::new();
        let mut piece = |extra: &[u64]| {
            let mut piece = always.clone();
            Bits::or(&mut piece, extra);
            Pieces::intern(&mut bits, piece)
        };
        let other = piece(&[]);
        let (mut null, mut truth) = (other, [other; 2]);
        let mut keys: Vec<(u64, Box<[u8]>, u32)> = Vec::new();
        for (key, rules) in &equal {
            match key {
                Key::Num(n) => {
                    bounds.push(*n);
                    nums.push((*n, rules.clone()));
                }
                Key::Str(s) => {
                    let text = s.as_bytes();
                    keys.push((ShortKey::of(text), Box::from(text), piece(rules)));
                }
                Key::Bool(b) => truth[usize::from(*b)] = piece(rules),
                Key::Null => null = piece(rules),
            }
        }
        keys.sort();

        bounds.sort();
        bounds.dedup_by(|a, b| a == b);
        let regions = match bounds.is_empty() {
            true => Vec::new(),
            false => {
                let mut isolate = super::Session::new();
                (0..bounds.len() * 2 + 1)
                    .map(|region| {
                        let mut bits = vec![0u64; words];
                        if !ranges.is_empty() {
                            let probe = Self::probe(&bounds, region);
                            isolate.set_environment(Variable::empty_object());
                            let _ = isolate.set_reference_value(Variable::Number(probe));
                            for (source, rules) in &ranges {
                                if isolate.run_unary(source).unwrap_or(false) {
                                    rules.iter().for_each(|r| Self::set(&mut bits, *r));
                                }
                            }
                        }
                        if region % 2 == 1 {
                            for (n, matched) in &nums {
                                if *n == bounds[region / 2] {
                                    Bits::or(&mut bits, matched);
                                }
                            }
                        }
                        piece(&bits)
                    })
                    .collect()
            }
        };
        let many = match keys.len() > Pieces::FEW {
            true => keys
                .iter()
                .map(|(_, key, piece)| (key.clone(), *piece))
                .collect(),
            false => HashMap::default(),
        };

        let mut broken = vec![0u64; words];
        let others: Vec<Other> = others
            .into_iter()
            .filter_map(|(source, label, rules)| {
                let mut bits = vec![0u64; words];
                rules.iter().for_each(|r| Self::set(&mut bits, *r));
                match LaneProgram::located(&source, ExpressionKind::Unary, label) {
                    Ok(program) => Some(Other {
                        program,
                        rules: bits,
                    }),
                    Err(_) => {
                        Bits::or(&mut broken, &bits);
                        None
                    }
                }
            })
            .collect();
        let mut owners = vec![None; rules];
        let mut optimistic = vec![0u64; words];
        for (index, other) in others.iter().enumerate() {
            Bits::or(&mut optimistic, &other.rules);
            for (rule, owner) in owners.iter_mut().enumerate() {
                if other.rules[rule / 64] >> (rule % 64) & 1 == 1 {
                    *owner = Some(index);
                }
            }
        }

        let ranged = !ranges.is_empty();
        Self {
            rules,
            words,
            ranged,
            scaled: Self::scaled_bounds(&bounds),
            overlapping: Self::dates_overlap(&keys),
            pieces: Pieces {
                bits,
                null,
                truth,
                keys,
                many,
                regions,
                other,
                failed: other,
            },
            bounds,
            others,
            owners,
            optimistic,
            broken,
        }
    }

    fn probe(bounds: &[Decimal], region: usize) -> Decimal {
        let i = region / 2;
        if region % 2 == 1 {
            return bounds[i];
        }
        match (i.checked_sub(1).map(|j| bounds[j]), bounds.get(i)) {
            (None, Some(b)) => b.checked_sub(Decimal::ONE).unwrap_or(*b),
            (Some(a), None) => a.checked_add(Decimal::ONE).unwrap_or(a),
            (Some(a), Some(b)) => b
                .checked_sub(a)
                .and_then(|gap| a.checked_add(gap / Decimal::TWO))
                .filter(|m| a < *m && *m < *b)
                .unwrap_or_else(|| a / Decimal::TWO + *b / Decimal::TWO),
            (None, None) => Decimal::ZERO,
        }
    }

    pub fn rules(&self) -> usize {
        self.rules
    }

    pub fn words(&self) -> usize {
        self.words
    }

    pub fn evaluate(
        &self,
        runner: &mut LaneRunner,
        values: &[Variable],
        envs: &[Scope],
        out: &mut Vec<u64>,
        context: &EvaluationContext,
    ) {
        let columns = Columns::new(values.len());
        let env = CellEnv {
            context,
            scopes: envs,
            columns: &columns,
            bind: &|_| Binding::Row,
        };
        self.evaluate_within(runner, values, &env, None, out)
    }

    pub fn programs(&self) -> impl Iterator<Item = &LaneProgram> {
        self.others.iter().map(|o| &o.program)
    }

    pub fn scopes(values: &[Variable], env: &CellEnv) -> Vec<Scope> {
        values
            .iter()
            .enumerate()
            .map(|(row, value)| Self::scope(value, env.scopes.get(row)))
            .collect()
    }

    fn run(
        program: &LaneProgram,
        runner: &mut LaneRunner,
        scopes: &[Scope],
        env: &CellEnv,
        rows: &[usize],
        mut sink: impl FnMut(usize, Option<bool>),
    ) {
        runner.evaluate_bound(
            program,
            env.context,
            scopes,
            env.columns,
            env.bind,
            Some(rows),
            |row, result| {
                sink(
                    row,
                    result
                        .ok()
                        .map(|values| matches!(values.as_slice(), [Variable::Bool(true)])),
                )
            },
        );
    }

    pub fn evaluate_within(
        &self,
        runner: &mut LaneRunner,
        values: &[Variable],
        env: &CellEnv,
        within: Option<&[u64]>,
        out: &mut Vec<u64>,
    ) {
        let words = self.words;
        self.indexed(values, out, env.context);
        if self.others.is_empty() {
            return;
        }
        let scopes = Self::scopes(values, env);
        for other in &self.others {
            let rows: Vec<usize> = match within {
                None => (0..values.len()).collect(),
                Some(mask) => (0..values.len())
                    .filter(|&row| {
                        mask[row * words..(row + 1) * words]
                            .iter()
                            .zip(&other.rules)
                            .any(|(m, r)| m & r != 0)
                    })
                    .collect(),
            };
            if rows.is_empty() {
                continue;
            }
            Self::run(&other.program, runner, &scopes, env, &rows, |row, pass| {
                if pass == Some(true) {
                    Bits::or(&mut out[row * words..(row + 1) * words], &other.rules);
                }
            });
        }
    }

    pub fn test(
        &self,
        runner: &mut LaneRunner,
        other: usize,
        scopes: &[Scope],
        env: &CellEnv,
        rows: &[usize],
        mut sink: impl FnMut(usize, Option<bool>),
    ) {
        let Some(other) = self.others.get(other) else {
            rows.iter().for_each(|&row| sink(row, Some(false)));
            return;
        };
        Self::run(&other.program, runner, scopes, env, rows, sink);
    }

    fn key_date(key: &[u8], context: &EvaluationContext) -> Option<Date> {
        let date = Date::from_text(&String::from_utf8_lossy(key), context.timezone());
        date.is_valid().then_some(date)
    }

    fn key_dates(pieces: &Pieces, context: &EvaluationContext) -> Vec<(Date, u32)> {
        pieces
            .keys
            .iter()
            .filter_map(|(_, key, piece)| Some((Self::key_date(key, context)?, *piece)))
            .collect()
    }

    fn region_at(&self, n: &Decimal) -> usize {
        match self.bounds.binary_search(n) {
            Ok(i) => i * 2 + 1,
            Err(i) => i * 2,
        }
    }

    pub fn ranged(&self) -> bool {
        self.ranged
    }

    pub fn indexed_column(
        &self,
        column: &Column,
        rows: usize,
        out: &mut Vec<u64>,
        context: &EvaluationContext,
    ) {
        let mut pieces: smallvec::SmallVec<[u32; 8]> = smallvec::smallvec![0; rows];
        self.classify(&self.pieces, column, rows, &mut pieces, context);
        out.clear();
        let bits = &self.pieces.bits;
        match self.words {
            1 => {
                let words: smallvec::SmallVec<[u64; 16]> =
                    bits.iter().map(|bits| bits[0]).collect();
                out.extend(pieces.iter().map(|piece| words[*piece as usize]));
            }
            _ => pieces
                .iter()
                .for_each(|piece| out.extend_from_slice(&bits[*piece as usize])),
        }
        if !self.overlapping {
            return;
        }
        let dates = Self::key_dates(&self.pieces, context);
        for (row, out) in out.chunks_exact_mut(self.words).enumerate() {
            let Some(date) = column.date(row).filter(Date::is_valid) else {
                continue;
            };
            for (_, piece) in dates.iter().filter(|(key, _)| *key == date) {
                Bits::or(out, &bits[*piece as usize]);
            }
        }
    }

    fn dates_overlap(keys: &[(u64, Box<[u8]>, u32)]) -> bool {
        let readings: Vec<(Date, Date)> = keys
            .iter()
            .filter_map(|(_, key, _)| {
                let text = String::from_utf8_lossy(key);
                let here = Date::from_text(&text, Tz::UTC);
                let there = Date::from_text(&text, Tz::Etc__GMTMinus14);
                (here.is_valid() || there.is_valid()).then_some((here, there))
            })
            .collect();
        readings.iter().enumerate().any(|(at, (here, there))| {
            readings[at + 1..].iter().any(|(other, elsewhere)| {
                match (here != there, other != elsewhere) {
                    // A forward zone transition can normalize distinct
                    // wall times to the same instant, including skipped days.
                    (true, true) => match (here.0, other.0) {
                        (Some(a), Some(b)) => a.timestamp().abs_diff(b.timestamp()) <= 86400,
                        _ => true,
                    },
                    (false, false) => here == other,
                    _ => true,
                }
            })
        })
    }

    pub fn pieces(&self, empty: &[u64]) -> Option<Pieces> {
        if !self.others.is_empty() || self.pieces.keys.len() > 64 || self.overlapping {
            return None;
        }
        let mut pieces = self.pieces.clone();
        pieces.failed = Pieces::intern(&mut pieces.bits, empty.to_vec());
        Some(pieces)
    }

    fn piece_of(&self, pieces: &Pieces, value: &Variable) -> u32 {
        match value {
            Variable::Null => pieces.null,
            Variable::Bool(b) => pieces.truth[usize::from(*b)],
            Variable::String(s) => pieces.text(s.as_bytes(), 0, s.len()),
            Variable::Number(n) => self.number_piece(pieces, n),
            _ => pieces.other,
        }
    }

    fn date_piece(
        pieces: &Pieces,
        date: Date,
        dates: &std::cell::OnceCell<Vec<(Date, u32)>>,
        context: &EvaluationContext,
    ) -> u32 {
        if !date.is_valid() {
            return pieces.other;
        }
        dates
            .get_or_init(|| Self::key_dates(pieces, context))
            .iter()
            .find(|(key, _)| *key == date)
            .map_or(pieces.other, |(_, piece)| *piece)
    }

    fn number_piece(&self, pieces: &Pieces, n: &Decimal) -> u32 {
        pieces
            .regions
            .get(self.region_at(n))
            .copied()
            .unwrap_or(pieces.other)
    }

    fn numbers_into(
        &self,
        pieces: &Pieces,
        column: &Column,
        parts: impl Iterator<Item = Option<(i64, u8)>>,
        out: &mut [u32],
    ) {
        if pieces.regions.is_empty() {
            for (row, piece) in out.iter_mut().enumerate() {
                *piece = match column.valid(row) {
                    true => pieces.other,
                    false => pieces.null,
                };
            }
            return;
        }
        let mut cached: smallvec::SmallVec<[Option<Option<Scaling>>; 20]> =
            smallvec::SmallVec::new();
        for ((row, piece), part) in out.iter_mut().enumerate().zip(parts) {
            if !column.valid(row) {
                *piece = pieces.null;
                continue;
            }
            let fast = part.and_then(|part| self.scaled_region(&mut cached, part));
            *piece = match fast {
                Some(region) => pieces.regions.get(region).copied().unwrap_or(pieces.other),
                None => match column.number(row) {
                    Some(n) => self.number_piece(pieces, &n),
                    None => pieces.null,
                },
            };
        }
    }

    fn regions_into(
        &self,
        pieces: &Pieces,
        column: &Column,
        values: &[i64],
        scale: u8,
        out: &mut [u32],
    ) -> bool {
        const CHUNK: usize = 256;
        let Some(Scaling { mult, bounds }) = self
            .scaling(scale)
            .filter(|scaling| !scaling.bounds.is_empty() && scaling.bounds.len() <= 16)
        else {
            return false;
        };
        let limit = (i64::MAX / mult) as u64;
        if mult != 1 && values.iter().any(|value| value.unsigned_abs() > limit) {
            return false;
        }
        for (values, out) in values.chunks(CHUNK).zip(out.chunks_mut(CHUNK)) {
            let mut regions = [0i64; CHUNK];
            for bound in &bounds {
                for (region, value) in regions.iter_mut().zip(values) {
                    let value = value.wrapping_mul(mult);
                    *region += 2 * i64::from(*bound < value) + i64::from(*bound == value);
                }
            }
            for (piece, region) in out.iter_mut().zip(regions) {
                *piece = pieces
                    .regions
                    .get(region as usize)
                    .copied()
                    .unwrap_or(pieces.other);
            }
        }
        if column.validity.is_some() {
            for (row, piece) in out.iter_mut().enumerate() {
                if !column.valid(row) {
                    *piece = pieces.null;
                }
            }
        }
        true
    }

    pub fn classify(
        &self,
        pieces: &Pieces,
        column: &Column,
        rows: usize,
        out: &mut [u32],
        context: &EvaluationContext,
    ) {
        let out = &mut out[..rows];
        if column.is_empty() {
            out.fill(pieces.null);
            return;
        }
        match column.values {
            Values::Text { offsets, data } if offsets.len() > rows => {
                let data = data.as_bytes();
                for (row, (piece, pair)) in out.iter_mut().zip(offsets.windows(2)).enumerate() {
                    *piece = match column.valid(row) {
                        false => pieces.null,
                        true => pieces.text(data, pair[0] as usize, pair[1] as usize),
                    };
                }
            }
            Values::Text { .. }
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => {
                for (row, piece) in out.iter_mut().enumerate() {
                    *piece = match (column.valid(row), column.bytes(row)) {
                        (true, Some(text)) => pieces.text(text, 0, text.len()),
                        (true, None) => pieces.other,
                        (false, _) => pieces.null,
                    };
                }
            }
            Values::Bool { bits, offset } => {
                for (row, piece) in out.iter_mut().enumerate() {
                    *piece = match column.valid(row) {
                        true => {
                            pieces.truth[usize::from(
                                bits.get((offset + row) / 64)
                                    .is_some_and(|w| w >> ((offset + row) % 64) & 1 == 1),
                            )]
                        }
                        false => pieces.null,
                    };
                }
            }
            Values::Scaled { mant, scale }
                if mant.len() >= rows
                    && scale.len() >= rows
                    && rows > 0
                    && scale[..rows].iter().fold(0, |odd, s| odd | (s ^ scale[0])) == 0
                    && self.regions_into(pieces, column, &mant[..rows], scale[0], out) => {}
            Values::Scaled { mant, scale } if mant.len() >= rows && scale.len() >= rows => self
                .numbers_into(
                    pieces,
                    column,
                    mant.iter()
                        .zip(scale)
                        .map(|(m, s)| Some(Scaled::normalize(*m, *s))),
                    out,
                ),
            Values::I64(values) if values.len() >= rows => {
                self.numbers_into(pieces, column, values.iter().map(|v| Some((*v, 0u8))), out)
            }
            Values::Dec(values) if values.len() >= rows => self.numbers_into(
                pieces,
                column,
                values.iter().map(|d| {
                    Some((
                        i64::try_from(d.mantissa()).ok()?,
                        u8::try_from(d.scale()).ok()?,
                    ))
                }),
                out,
            ),
            Values::Dict { keys, values } if values.len() <= rows.saturating_mul(2) + 64 => {
                // The entire bounded dictionary is classified once. Bind
                // its own mask here, independently of the outer codes.
                let dictionary = values.column().resolved();
                let size = dictionary.len();
                let mut coded = vec![0u32; size];
                self.classify(pieces, &dictionary, size, &mut coded, context);
                for (row, piece) in out.iter_mut().enumerate() {
                    let code = keys
                        .get(row)
                        .and_then(|k| usize::try_from(*k).ok())
                        .filter(|c| *c < size);
                    *piece = match (column.valid(row), code) {
                        (true, Some(code)) => coded[code],
                        _ => pieces.null,
                    };
                }
            }
            _ => {
                let dates = std::cell::OnceCell::new();
                for (row, piece) in out.iter_mut().enumerate() {
                    *piece = match (column.date(row), column.borrowed(row)) {
                        (Some(date), _) => Self::date_piece(pieces, date, &dates, context),
                        (None, Some(value)) => self.piece_of(pieces, value),
                        (None, None) => self.piece_of(pieces, &column.variable(row)),
                    };
                }
            }
        }
    }

    pub fn evaluate_indexed_column(
        &self,
        column: &Column,
        rows: usize,
        out: &mut Vec<u64>,
        context: &EvaluationContext,
    ) {
        self.indexed_column(column, rows, out, context);
        for row in 0..rows {
            Bits::or(
                &mut out[row * self.words..(row + 1) * self.words],
                &self.optimistic,
            );
        }
    }

    pub fn peelable(&self) -> bool {
        self.others.iter().all(|other| {
            let p = other.program.program();
            !p.opaque()
                && !p.writes_env
                && !p.draws
                && p.site_keys.iter().all(|key| key.as_deref() == Some("$"))
        })
    }

    pub fn others(&self) -> usize {
        self.others.len()
    }

    pub fn broken(&self) -> &[u64] {
        &self.broken
    }

    pub fn other(&self, index: usize) -> Option<(&LaneProgram, &[u64])> {
        self.others
            .get(index)
            .map(|other| (&other.program, other.rules.as_slice()))
    }

    pub fn owner(&self, rule: usize) -> Option<usize> {
        self.owners.get(rule).copied().flatten()
    }

    pub fn evaluate_indexed(
        &self,
        values: &[Variable],
        out: &mut Vec<u64>,
        context: &EvaluationContext,
    ) {
        self.indexed(values, out, context);
        for row in 0..values.len() {
            Bits::or(
                &mut out[row * self.words..(row + 1) * self.words],
                &self.optimistic,
            );
        }
    }

    fn scope(value: &Variable, env: Option<&Scope>) -> Scope {
        let mut scope = Scope::new(env.map_or(Variable::Null, |e| e.base().clone()));
        if let Some(env) = env {
            for (k, v) in env.locals() {
                scope.set_local(k.clone(), v.clone());
            }
        }
        scope.set_local(Variable::dollar_key(), value.clone());
        scope
    }

    fn indexed(&self, values: &[Variable], out: &mut Vec<u64>, context: &EvaluationContext) {
        self.indexed_column(
            &Column::new(Values::Any(values)),
            values.len(),
            out,
            context,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lane::Dictionary;

    #[test]
    fn zero_bound_classifies_normalized_values_in_uniform_mixed_and_coded_columns() {
        let cells = CellSet::compile(&[Some("> 0"), Some("0"), Some("< 0")], &[]);
        assert_eq!(cells.others(), 0);
        assert!(cells.scaling(28).is_some());
        assert!(cells.scaling(29).is_none() && cells.scaling(255).is_none());
        let context = EvaluationContext::default();
        let check = |column: Column<'_>, expected: &[u64]| {
            let mut actual = Vec::new();
            cells.evaluate_indexed_column(&column, expected.len(), &mut actual, &context);
            assert_eq!(actual, expected);
            let rows: Vec<_> = (0..expected.len()).map(|i| column.variable(i)).collect();
            cells.evaluate_indexed(&rows, &mut actual, &context);
            assert_eq!(actual, expected);
        };
        check(
            Column::new(Values::Scaled {
                mant: &[9],
                scale: &[29],
            }),
            &[2],
        );
        check(
            Column::new(Values::Scaled {
                mant: &[9],
                scale: &[28],
            }),
            &[1],
        );
        let mant = &[9, -9, 19, -19, i64::MAX, 1, 1];
        let scale = &[29, 29, 29, 29, 255, 28, 0];
        let valid = &[0b0111111];
        check(
            Column::with_validity(Values::Scaled { mant, scale }, valid, 0),
            &[2, 2, 1, 4, 2, 1, 0],
        );
        check(
            Column::new(Values::Dict {
                keys: &[3, 0, 2, 1, 5, 4, 0, 6, -1],
                values: Dictionary::Scaled {
                    mant,
                    scale,
                    valid: Some(valid),
                },
            }),
            &[4, 2, 1, 2, 1, 2, 2, 0, 0],
        );
    }
}
