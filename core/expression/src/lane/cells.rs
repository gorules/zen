use crate::context::EvaluationContext;
use crate::lane::date::Date;
use crate::lane::{Binding, Column, Columns, Kind, LaneProgram, LaneRunner, Values};
use crate::lane::{Bits, ShortKey};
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

type Keyed = (u64, Box<[u8]>, Vec<u64>);

type KeyDates<'s> = std::cell::OnceCell<Vec<(Date, &'s Vec<u64>)>>;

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

pub struct Pieces {
    pub bits: Vec<Vec<u64>>,
    null: u32,
    truth: [u32; 2],
    keys: Vec<(u64, usize, Box<[u8]>, u32)>,
    text: u32,
    regions: Vec<u32>,
    other: u32,
    pub failed: u32,
}

impl Pieces {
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
    fn text(&self, text: &[u8]) -> u32 {
        let (word, len) = (ShortKey::of(text), text.len());
        self.keys
            .iter()
            .find(|(w, l, key, _)| *w == word && *l == len && (len <= 8 || key.as_ref() == text))
            .map_or(self.text, |(_, _, _, piece)| *piece)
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
    always: Vec<u64>,
    strs: HashMap<Box<[u8]>, Vec<u64>>,
    few: Option<Vec<Keyed>>,
    scaled: Option<(u32, Vec<i128>)>,
    bools: [Option<Vec<u64>>; 2],
    null: Option<Vec<u64>>,
    bounds: Vec<Decimal>,
    regions: Vec<Vec<u64>>,
    others: Vec<Other>,
    owners: Vec<Option<usize>>,
    optimistic: Vec<u64>,
    broken: Vec<u64>,
    ranged: bool,
}

impl CellSet {
    const FEW: usize = 8;

    fn prefix(text: &[u8]) -> u64 {
        text.iter()
            .take(7)
            .enumerate()
            .fold((text.len().min(255) as u64) << 56, |word, (at, byte)| {
                word | u64::from(*byte) << (at * 8)
            })
    }

    fn text(&self, text: &[u8]) -> Option<&Vec<u64>> {
        match &self.few {
            Some(few) => {
                let prefix = Self::prefix(text);
                few.iter()
                    .find(|(p, k, _)| *p == prefix && (text.len() < 8 || k.as_ref() == text))
                    .map(|(_, _, v)| v)
            }
            None => self.strs.get(text),
        }
    }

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
        cached: &mut Vec<Option<Option<Scaling>>>,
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

    fn numbers(
        &self,
        column: &Column,
        rows: usize,
        out: &mut [u64],
        context: &EvaluationContext,
    ) -> bool {
        let words = self.words;
        let parts = |row: usize| -> Option<(i64, u8)> {
            match column.values {
                Values::Scaled { mant, scale } => Some((*mant.get(row)?, *scale.get(row)?)),
                Values::I64(values) => Some((*values.get(row)?, 0)),
                Values::Dec(values) => {
                    let d = values.get(row)?;
                    Some((
                        i64::try_from(d.mantissa()).ok()?,
                        u8::try_from(d.scale()).ok()?,
                    ))
                }
                _ => None,
            }
        };
        if !matches!(
            column.values,
            Values::Scaled { .. } | Values::I64(_) | Values::Dec(_)
        ) || column.len() < rows
        {
            return false;
        }
        if self.regions.is_empty() {
            for (row, bits) in out.chunks_exact_mut(words).enumerate().take(rows) {
                bits.copy_from_slice(&self.always);
                if !column.valid(row) {
                    if let Some(matched) = &self.null {
                        Bits::or(bits, matched);
                    }
                }
            }
            return true;
        }
        if self.scaled.is_none() {
            return false;
        }
        let mut cached: Vec<Option<Option<Scaling>>> = Vec::new();
        for (row, bits) in out.chunks_exact_mut(words).enumerate().take(rows) {
            if !column.valid(row) {
                bits.copy_from_slice(&self.always);
                if let Some(matched) = &self.null {
                    Bits::or(bits, matched);
                }
                continue;
            }
            let fast = parts(row).and_then(|part| self.scaled_region(&mut cached, part));
            match fast.and_then(|region| self.regions.get(region)) {
                Some(region) => bits
                    .iter_mut()
                    .zip(self.always.iter().zip(region))
                    .for_each(|(b, (a, r))| *b = a | r),
                None => self.row_bits(
                    column,
                    row,
                    (true, false, false),
                    bits,
                    &KeyDates::new(),
                    context,
                ),
            }
        }
        true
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
        let mut strs: HashMap<Box<[u8]>, Vec<u64>> = HashMap::default();
        let mut bools: [Option<Vec<u64>>; 2] = [None, None];
        let mut null: Option<Vec<u64>> = None;
        for (key, bits) in equal {
            match key {
                Key::Num(n) => {
                    bounds.push(n);
                    nums.push((n, bits));
                }
                Key::Str(s) => {
                    strs.insert(Box::from(s.as_bytes()), bits);
                }
                Key::Bool(b) => bools[usize::from(b)] = Some(bits),
                Key::Null => null = Some(bits),
            }
        }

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
                        bits
                    })
                    .collect()
            }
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
            always,
            ranged,
            few: (strs.len() <= Self::FEW).then(|| {
                strs.iter()
                    .map(|(k, v)| (Self::prefix(k), k.clone(), v.clone()))
                    .collect()
            }),
            scaled: Self::scaled_bounds(&bounds),
            strs,
            bools,
            null,
            bounds,
            regions,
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

    fn matched(&self, value: &Variable) -> Option<&Vec<u64>> {
        match value {
            Variable::String(s) => self.text(s.as_bytes()),
            Variable::Bool(b) => self.bools[usize::from(*b)].as_ref(),
            Variable::Null => self.null.as_ref(),
            _ => None,
        }
    }

    fn key_date(key: &[u8], context: &EvaluationContext) -> Option<Date> {
        let date = Date::from_text(&String::from_utf8_lossy(key), context.timezone());
        date.is_valid().then_some(date)
    }

    fn key_dates(&self, context: &EvaluationContext) -> Vec<(Date, &Vec<u64>)> {
        match &self.few {
            Some(few) => few
                .iter()
                .filter_map(|(_, k, v)| Some((Self::key_date(k, context)?, v)))
                .collect(),
            None => self
                .strs
                .iter()
                .filter_map(|(k, v)| Some((Self::key_date(k, context)?, v)))
                .collect(),
        }
    }

    fn region_at(&self, n: &Decimal) -> usize {
        match self.bounds.binary_search(n) {
            Ok(i) => i * 2 + 1,
            Err(i) => i * 2,
        }
    }

    fn region(&self, n: &Decimal) -> Option<&Vec<u64>> {
        self.regions.get(self.region_at(n))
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
        let words = self.words;
        out.clear();
        out.resize(rows * words, 0);
        let numeric = matches!(column.kind(), Kind::Num);
        let text = matches!(column.kind(), Kind::Str);
        let boolean = matches!(column.values, Values::Bool { .. });
        let dates = KeyDates::new();
        if column.is_empty() && rows > 0 {
            let (first, rest) = out.split_at_mut(words);
            self.row_bits(column, 0, (numeric, text, boolean), first, &dates, context);
            rest.chunks_exact_mut(words)
                .for_each(|chunk| chunk.copy_from_slice(first));
            return;
        }
        if let Values::Dict { keys, values } = column.values {
            let dictionary = values.column();
            let size = dictionary.len();
            if keys.len() >= rows && size <= rows.saturating_mul(2) + 64 {
                let mut table = Vec::new();
                self.indexed_column(&dictionary, size, &mut table, context);
                for (row, bits) in out.chunks_exact_mut(words).enumerate() {
                    let code = usize::try_from(keys[row]).ok().filter(|&c| c < size);
                    match (column.valid(row), code) {
                        (true, Some(code)) => {
                            bits.copy_from_slice(&table[code * words..(code + 1) * words])
                        }
                        _ => self.row_bits(
                            column,
                            row,
                            (numeric, text, boolean),
                            bits,
                            &dates,
                            context,
                        ),
                    }
                }
                return;
            }
        }
        if numeric && self.numbers(column, rows, out, context) {
            return;
        }
        if words == 1 && self.indexed_word(column, rows, out) {
            return;
        }
        for row in 0..rows {
            self.row_bits(
                column,
                row,
                (numeric, text, boolean),
                &mut out[row * words..(row + 1) * words],
                &dates,
                context,
            );
        }
    }

    fn indexed_word(&self, column: &Column, rows: usize, out: &mut [u64]) -> bool {
        let always = self.always[0];
        let null = self.null.as_ref().map_or(0, |m| m[0]);
        let word = |matched: Option<&Vec<u64>>| matched.map_or(0, |m| m[0]);
        let texts = |offsets: &[i32], data: &[u8], out: &mut [u64]| {
            for (row, bits) in out.iter_mut().enumerate().take(rows) {
                *bits = always
                    | match column.valid(row) {
                        false => null,
                        true => {
                            let (a, b) = (offsets[row] as usize, offsets[row + 1] as usize);
                            word(data.get(a..b).and_then(|t| self.text(t)))
                        }
                    };
            }
        };
        match column.values {
            Values::Bool { bits, offset } => {
                let on = word(self.bools[1].as_ref());
                let off = word(self.bools[0].as_ref());
                for (row, out) in out.iter_mut().enumerate().take(rows) {
                    *out = always
                        | match column.valid(row) {
                            false => null,
                            true => match bits
                                .get((offset + row) / 64)
                                .map(|w| w >> ((offset + row) % 64) & 1 == 1)
                            {
                                Some(true) => on,
                                Some(false) => off,
                                None => 0,
                            },
                        };
                }
            }
            Values::Text { offsets, data } if offsets.len() > rows => {
                texts(offsets, data.as_bytes(), out)
            }
            Values::Utf8 { offsets, data } if offsets.len() > rows => texts(offsets, data, out),
            _ => return false,
        }
        true
    }

    fn row_bits<'s>(
        &'s self,
        column: &Column,
        row: usize,
        (numeric, text, boolean): (bool, bool, bool),
        bits: &mut [u64],
        dates: &KeyDates<'s>,
        context: &EvaluationContext,
    ) {
        bits.copy_from_slice(&self.always);
        if !column.valid(row) {
            if let Some(matched) = &self.null {
                Bits::or(bits, matched);
            }
            return;
        }
        match (numeric, text, boolean) {
            (true, _, _) => {
                let Some(n) = column.number(row) else {
                    if let Some(matched) = &self.null {
                        Bits::or(bits, matched);
                    }
                    return;
                };
                if let Some(region) = self.region(&n) {
                    Bits::or(bits, region);
                }
            }
            (_, true, _) => {
                let matched = match column.bytes(row) {
                    Some(text) => self.text(text),
                    None => self.null.as_ref(),
                };
                if let Some(matched) = matched {
                    Bits::or(bits, matched);
                }
            }
            (_, _, true) => {
                if let Some(matched) = column
                    .boolean(row)
                    .and_then(|b| self.bools[usize::from(b)].as_ref())
                {
                    Bits::or(bits, matched);
                }
            }
            _ => {
                if let Some(date) = column.date(row) {
                    if date.is_valid() {
                        for (key, matched) in dates.get_or_init(|| self.key_dates(context)) {
                            if *key == date {
                                Bits::or(bits, matched);
                            }
                        }
                    }
                    return;
                }
                let value = column.variable(row);
                if let Some(matched) = self.matched(&value) {
                    Bits::or(bits, matched);
                }
                if let Variable::Number(n) = &value {
                    if let Some(region) = self.region(n) {
                        Bits::or(bits, region);
                    }
                }
            }
        }
    }

    fn dates_overlap(&self) -> bool {
        use crate::lane::date::Date;
        let readings: Vec<(Date, Date)> = self
            .strs
            .iter()
            .filter_map(|(key, _)| {
                let text = String::from_utf8_lossy(key);
                let here = Date::from_text(&text, Tz::UTC);
                let there = Date::from_text(&text, Tz::Etc__GMTMinus14);
                (here.is_valid() || there.is_valid()).then_some((here, there))
            })
            .collect();
        readings.iter().enumerate().any(|(at, (here, there))| {
            readings[at + 1..].iter().any(|(other, elsewhere)| {
                match (here != there, other != elsewhere) {
                    (true, true) | (false, false) => here == other,
                    _ => true,
                }
            })
        })
    }

    pub fn pieces(&self, empty: &[u64]) -> Option<Pieces> {
        if !self.others.is_empty() || self.strs.len() > 64 || self.dates_overlap() {
            return None;
        }
        let mut bits: Vec<Vec<u64>> = Vec::new();
        let with = |extra: Option<&Vec<u64>>| {
            let mut piece = self.always.clone();
            if let Some(extra) = extra {
                Bits::or(&mut piece, extra);
            }
            piece
        };
        let null = Pieces::intern(&mut bits, with(self.null.as_ref()));
        let truth = [
            Pieces::intern(&mut bits, with(self.bools[0].as_ref())),
            Pieces::intern(&mut bits, with(self.bools[1].as_ref())),
        ];
        let keys = self
            .strs
            .iter()
            .map(|(key, matched)| {
                let piece = Pieces::intern(&mut bits, with(Some(matched)));
                (ShortKey::of(key), key.len(), key.clone(), piece)
            })
            .collect();
        let text = Pieces::intern(&mut bits, with(None));
        let regions = self
            .regions
            .iter()
            .map(|r| Pieces::intern(&mut bits, with(Some(r))))
            .collect();
        let other = text;
        let failed = Pieces::intern(&mut bits, empty.to_vec());
        Some(Pieces {
            bits,
            null,
            truth,
            keys,
            text,
            regions,
            other,
            failed,
        })
    }

    fn piece_of(&self, pieces: &Pieces, value: &Variable) -> u32 {
        match value {
            Variable::Null => pieces.null,
            Variable::Bool(b) => pieces.truth[usize::from(*b)],
            Variable::String(s) => pieces.text(s.as_bytes()),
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
            .get_or_init(|| {
                pieces
                    .keys
                    .iter()
                    .filter_map(|(_, _, key, piece)| Some((Self::key_date(key, context)?, *piece)))
                    .collect()
            })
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
        let mut cached: Vec<Option<Option<Scaling>>> = Vec::new();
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
                        true => match data.get(pair[0] as usize..pair[1] as usize) {
                            Some(text) => pieces.text(text),
                            None => pieces.text,
                        },
                    };
                }
            }
            Values::Text { .. }
            | Values::Utf8 { .. }
            | Values::LargeUtf8 { .. }
            | Values::Strs(_) => {
                for (row, piece) in out.iter_mut().enumerate() {
                    *piece = match (column.valid(row), column.bytes(row)) {
                        (true, Some(text)) => pieces.text(text),
                        (true, None) => pieces.text,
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
            Values::Scaled { mant, scale } if mant.len() >= rows && scale.len() >= rows => self
                .numbers_into(
                    pieces,
                    column,
                    mant.iter().zip(scale).map(|(m, s)| Some((*m, *s))),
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
            Values::Dict { keys, values } => {
                let dictionary = values.column();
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
                    *piece = match column.date(row) {
                        Some(date) => Self::date_piece(pieces, date, &dates, context),
                        None => self.piece_of(pieces, &column.variable(row)),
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
