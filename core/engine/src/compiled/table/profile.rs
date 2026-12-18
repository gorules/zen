use crate::compiled::pinning::Located;
use crate::policy::blocks::{DecisionTableIr, ROW_ID_KEY};
use ahash::HashMap;
use std::cell::OnceCell;
use std::sync::Arc;
use zen_expression::lane::{LaneProgram, SourceInfo, Term};
use zen_types::decision::{DecisionTableContent, DecisionTableHitPolicy};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Resolve {
    Row,
    Column,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Rows {
    Objects,
    Fields,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Empty {
    Absent,
    Fill,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Errors {
    Lenient,
    Strict,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) struct Profile {
    pub resolve: Resolve,
    pub rows: Rows,
    pub empty: Empty,
    pub errors: Errors,
    pub trim: bool,
}

impl Profile {
    pub const GRAPH: Profile = Profile {
        resolve: Resolve::Row,
        rows: Rows::Objects,
        empty: Empty::Absent,
        errors: Errors::Lenient,
        trim: true,
    };

    pub const POLICY: Profile = Profile {
        resolve: Resolve::Column,
        rows: Rows::Fields,
        empty: Empty::Fill,
        errors: Errors::Strict,
        trim: true,
    };

    pub fn strict(&self) -> bool {
        self.errors == Errors::Strict
    }
}

type Raw = HashMap<Arc<str>, Arc<str>>;
type Rule = HashMap<Arc<str>, Term>;

pub(crate) struct InputIr<'t> {
    pub id: &'t Arc<str>,
    pub field: Option<&'t str>,
    pub value: Option<Term>,
    pub rowed: bool,
    broken: OnceCell<bool>,
}

impl<'t> InputIr<'t> {
    fn new(id: &'t Arc<str>, field: Option<&'t str>) -> Self {
        Self {
            id,
            field,
            value: None,
            rowed: false,
            broken: OnceCell::new(),
        }
    }

    pub fn broken(&self) -> bool {
        *self.broken.get_or_init(|| {
            self.field
                .is_some_and(|field| LaneProgram::standard(field).is_err())
        })
    }
}

pub(crate) struct OutputIr<'t> {
    pub id: &'t Arc<str>,
    pub path: &'t str,
    pub collect: bool,
}

// A rule can leave a field bound to `$` even when the rule itself misses.
// These predicates tell us whether the walk reached a later input. They run
// before the fields or cells that consume them, in dependency order.
#[derive(Default)]
pub(super) struct Guards {
    pub steps: Vec<Guard>,
    pub before_fields: usize,
}

pub(super) enum Guard {
    Test(Box<LaneProgram>),
    Bound(usize),
}

pub(crate) struct TableIr<'t> {
    pub profile: Profile,
    pub collect: bool,
    pub inputs: Vec<InputIr<'t>>,
    pub outputs: Vec<OutputIr<'t>>,
    pub rules: Vec<Rule>,
    pub ids: Vec<Arc<str>>,
    site: &'t str,
    raw: &'t [Raw],
}

impl<'t> TableIr<'t> {
    pub fn graph(content: &'t DecisionTableContent) -> Self {
        Self {
            profile: Profile::GRAPH,
            collect: matches!(content.hit_policy, DecisionTableHitPolicy::Collect),
            inputs: content
                .inputs
                .iter()
                .map(|input| InputIr::new(&input.id, input.field.as_deref()))
                .collect(),
            outputs: content
                .outputs
                .iter()
                .map(|output| {
                    let (path, collect) = output.write_path();
                    OutputIr {
                        id: &output.id,
                        path,
                        collect,
                    }
                })
                .collect(),
            rules: Vec::new(),
            ids: Vec::new(),
            site: "",
            raw: &content.rules,
        }
    }

    pub fn policy(ir: &'t DecisionTableIr) -> Self {
        Self {
            profile: Profile::POLICY,
            collect: ir.outputs.iter().any(|o| !o.field.is_empty())
                && ir
                    .outputs
                    .iter()
                    .filter(|o| !o.field.is_empty())
                    .all(|o| o.collect),
            inputs: ir
                .inputs
                .iter()
                .filter(|input| {
                    ir.rules
                        .iter()
                        .any(|rule| rule.get(&input.id).is_some_and(|cell| !cell.is_empty()))
                })
                .map(|input| InputIr::new(&input.id, input.field.as_deref()))
                .collect(),
            outputs: ir
                .outputs
                .iter()
                .map(|o| OutputIr {
                    id: &o.id,
                    path: &o.field,
                    collect: o.collect,
                })
                .collect(),
            rules: Vec::new(),
            ids: Vec::new(),
            site: "",
            raw: &ir.rules,
        }
    }

    pub fn at(self, site: &'t str) -> Self {
        Self { site, ..self }
    }

    pub fn cell<'r>(&self, rule: &'r Rule, id: &str) -> Option<&'r Term> {
        rule.get(id)
    }

    pub fn draws(&self, rule: usize) -> bool {
        self.inputs
            .iter()
            .map(|input| input.id)
            .chain(self.outputs.iter().map(|output| output.id))
            .any(|id| self.label(rule, id) != 0)
    }

    pub fn label(&self, rule: usize, column: &str) -> u64 {
        match self.cell(&self.rules[rule], column) {
            Some(cell) if cell.any(&SourceInfo::draws) => {
                Located::cell(self.site, &self.ids[rule], column)
            }
            _ => 0,
        }
    }

    pub(super) fn valid_input(&self, input: &InputIr, rule: usize) -> bool {
        let field = input.field.filter(|f| !f.trim().is_empty());
        field.is_none_or(|f| SourceInfo::parses(f, false))
            && self.raw[rule]
                .get(input.id)
                .is_some_and(|cell| SourceInfo::parses(cell, field.is_some()))
    }

    pub fn labels(&self, column: &str) -> Vec<u64> {
        (0..self.rules.len())
            .map(|rule| self.label(rule, column))
            .collect()
    }

    pub fn field_label(&self, input: &InputIr, field: &str) -> u64 {
        let draws = match &input.value {
            Some(value) => value.any(&SourceInfo::draws),
            None => SourceInfo::draws(field),
        };
        let owner = self
            .inputs
            .iter()
            .find(|other| other.field == input.field)
            .map_or(input.id, |other| other.id);
        match draws {
            true => Located::field(self.site, owner),
            false => 0,
        }
    }

    pub fn cells(&self, id: &str) -> Vec<Option<&Term>> {
        self.rules.iter().map(|rule| self.cell(rule, id)).collect()
    }

    pub(super) fn resolved(mut self, sequential: bool) -> (Self, Guards) {
        self.ids = self
            .raw
            .iter()
            .enumerate()
            .map(|(at, rule)| {
                rule.get(ROW_ID_KEY)
                    .cloned()
                    .unwrap_or_else(|| Arc::from(at.to_string()))
            })
            .collect();
        self.rules = self
            .raw
            .iter()
            .map(|cells| {
                cells
                    .iter()
                    .filter(|(_, cell)| !cell.is_empty())
                    .map(|(id, cell)| (id.clone(), Term::Text(cell.clone())))
                    .collect()
            })
            .collect();
        // Ordered graph tables bind $ as each cell is reached. Keep the original
        // programs for dependency analysis, but never expand all earlier paths
        // into a guard tree that the ordered evaluator cannot use.
        if sequential {
            return (self, Guards::default());
        }
        let ids: Vec<(usize, &Arc<str>)> = self
            .inputs
            .iter()
            .enumerate()
            .filter(|(_, input)| match input.field {
                None => true,
                Some(field) => self.profile.strict() && field.trim().is_empty(),
            })
            .map(|(at, input)| (at, input.id))
            .chain(self.outputs.iter().map(|o| (self.inputs.len(), o.id)))
            .collect();
        let strict = self.profile.strict();
        let mut guards = Guards::default();
        let mut fields: Vec<(usize, Option<Term>)> = Vec::new();
        let mut chained = Walk::new(&self, Refs::Chains, &mut guards);
        for at in 0..self.inputs.len() {
            if chained.field(at).is_some_and(Walk::reads) {
                fields.push((at, Some(chained.first(at, self.rules.len()))));
            }
        }
        guards.before_fields = guards.steps.len();
        let mut walk = Walk::new(&self, Refs::Columns, &mut guards);
        let mut rewritten: Vec<(usize, Arc<str>, Term)> = Vec::new();
        for at in 0..self.inputs.len() {
            if walk.field(at).is_none() {
                continue;
            }
            let rowed = (0..self.rules.len()).any(|rule| {
                walk.filled(rule, at).is_some_and(|cell| {
                    SourceInfo::parses(cell, true)
                        && (SourceInfo::whole_root(cell, true)
                            || (strict && SourceInfo::reads_env(cell)))
                })
            });
            if !rowed {
                continue;
            }
            for rule in 0..self.rules.len() {
                let Some(cell) = walk.filled(rule, at) else {
                    continue;
                };
                let test = walk
                    .rooted(rule, at, cell)
                    .map_or_else(|| Term::text(cell), Term::truth);
                rewritten.push((rule, self.inputs[at].id.clone(), test));
            }
            fields.push((at, None));
        }
        for (rule, cells) in self.rules.iter().enumerate() {
            for &(at, id) in &ids {
                let Some(cell) = self
                    .cell(cells, id)
                    .and_then(Term::source)
                    .filter(|cell| Walk::reads(cell))
                else {
                    continue;
                };
                rewritten.push((
                    rule,
                    id.clone(),
                    walk.dollar(rule, at).apply(Term::text(cell)),
                ));
            }
        }
        for (at, value) in fields {
            match value {
                Some(value) => self.inputs[at].value = Some(value),
                None => self.inputs[at].rowed = true,
            }
        }
        for (rule, id, term) in rewritten {
            self.rules[rule].insert(id, term);
        }
        (self, guards)
    }

    pub fn written(&self) -> impl Iterator<Item = &OutputIr<'t>> {
        self.outputs.iter().filter(|o| !o.path.is_empty())
    }
}

#[derive(Clone)]
struct Dollar {
    value: Term,
    merged: Term,
}

impl Dollar {
    fn unbound(strict: bool) -> Self {
        Self {
            // Until a graph field succeeds, keep the normal distinction
            // between a bare lookup on a scalar and a member path.
            value: Term::text(if strict { "$root['$']" } else { "$" }),
            merged: Term::Bool(false),
        }
    }

    fn bound(value: Term) -> Self {
        Self {
            value,
            merged: Term::Bool(true),
        }
    }

    fn choose(test: Option<Term>, yes: Self, no: Self) -> Self {
        Self {
            value: Walk::choose(test.clone(), yes.value, no.value),
            merged: Walk::choose(test, yes.merged, no.merged),
        }
    }

    fn apply(&self, source: Term) -> Term {
        Term::bind(source, self.value.clone(), self.merged.clone())
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Refs {
    Columns,
    Chains,
}

struct Walk<'w, 't> {
    guards: &'w mut Guards,
    reached: HashMap<(usize, usize), Term>,
    tests: HashMap<Term, Term>,
    bound: HashMap<usize, Term>,
    ir: &'w TableIr<'t>,
    refs: Refs,
    carried: Vec<Option<Dollar>>,
    values: HashMap<(usize, usize), Term>,
}

impl<'w, 't> Walk<'w, 't> {
    fn new(ir: &'w TableIr<'t>, refs: Refs, guards: &'w mut Guards) -> Self {
        Self {
            guards,
            reached: HashMap::default(),
            tests: HashMap::default(),
            bound: HashMap::default(),
            ir,
            refs,
            carried: vec![None; ir.rules.len()],
            values: HashMap::default(),
        }
    }

    fn reads(source: &str) -> bool {
        SourceInfo::parses(source, false)
            && (SourceInfo::reads_dollar(source) || SourceInfo::whole_root(source, false))
    }

    fn field(&self, at: usize) -> Option<&'w str> {
        let input = self.ir.inputs.get(at)?;
        input.field.filter(|_| !input.broken())
    }

    fn filled(&self, rule: usize, at: usize) -> Option<&'w str> {
        let ir: &'w TableIr = self.ir;
        ir.cell(&ir.rules[rule], ir.inputs[at].id)?.source()
    }

    fn binds(&self, rule: usize, at: usize) -> bool {
        self.field(at).is_some() && self.filled(rule, at).is_some()
    }

    fn choose(test: Option<Term>, yes: Term, no: Term) -> Term {
        match test {
            None => yes,
            Some(_) if yes == no => yes,
            Some(test) => Term::choose(test, yes, no),
        }
    }

    fn value(&mut self, rule: usize, at: usize) -> Term {
        let field = self.field(at).unwrap_or_default();
        match (self.refs, Self::reads(field)) {
            (Refs::Columns, _) | (Refs::Chains, false) => return Term::field(at),
            (Refs::Chains, true) => {}
        }
        if let Some(value) = self.values.get(&(rule, at)) {
            return value.clone();
        }
        let value = self.first(at, rule);
        self.values.insert((rule, at), value.clone());
        value
    }

    fn first(&mut self, at: usize, rule: usize) -> Term {
        let text = self.field(at).unwrap_or_default();
        let field = Term::text(text);
        let rules = self.ir.rules.len();
        let same: Vec<usize> = (0..self.ir.inputs.len())
            .filter(|&k| self.field(k) == Some(text))
            .collect();
        let mut chain = match rule < rules {
            true => self.dollar(rule, at).apply(field.clone()),
            false => Term::text("null"),
        };
        let earlier = (0..rule.min(rules))
            .flat_map(|r| same.iter().map(move |&k| (r, k)))
            .chain(
                same.iter()
                    .filter(|&&k| k < at && rule < rules)
                    .map(|&k| (rule, k)),
            )
            .collect::<Vec<_>>();
        for (r, k) in earlier.into_iter().rev() {
            if self.binds(r, k) {
                let here = self.dollar(r, k).apply(field.clone());
                chain = Self::choose(self.reached(r, k), here, chain);
            }
        }
        chain
    }

    fn dollar(&mut self, rule: usize, at: usize) -> Dollar {
        match (0..at).rev().find(|&k| self.binds(rule, k)) {
            Some(k) => Dollar::bound(self.value(rule, k)),
            None => self.carry(rule),
        }
    }

    fn carry(&mut self, rule: usize) -> Dollar {
        if let Some(done) = self.carried[rule].clone() {
            return done;
        }
        let value = match rule.checked_sub(1) {
            None => Dollar::unbound(self.ir.profile.strict()),
            Some(previous) => self.end(previous),
        };
        self.carried[rule] = Some(value.clone());
        value
    }

    // The walker replaces its previous reference only when evaluating
    // the field succeeded. A failed comparison still leaves that field set.
    fn bound(&mut self, at: usize) -> Option<Term> {
        if self.ir.profile.strict() || self.refs == Refs::Chains {
            return None;
        }
        let slot = self.bound.entry(at).or_insert_with(|| {
            let slot = Term::field(self.ir.inputs.len() + self.guards.steps.len());
            self.guards.steps.push(Guard::Bound(at));
            slot
        });
        Some(slot.clone())
    }

    fn end(&mut self, rule: usize) -> Dollar {
        let mut chain: Option<Dollar> = None;
        for at in 0..self.ir.inputs.len() {
            if !self.binds(rule, at) {
                continue;
            }
            let here = Dollar::bound(self.value(rule, at));
            let test = match (self.reached(rule, at), self.bound(at)) {
                (Some(reached), Some(bound)) => Some(Term::all(vec![reached, bound])),
                (test, bound) => test.or(bound),
            };
            chain = Some(match (chain.take(), &test) {
                (Some(chain), _) => Dollar::choose(test, here, chain),
                (None, None) => here,
                (None, Some(_)) => Dollar::choose(test, here, self.carry(rule)),
            });
        }
        chain.unwrap_or_else(|| self.carry(rule))
    }

    fn rooted(&mut self, rule: usize, at: usize, cell: &str) -> Option<Term> {
        if !SourceInfo::parses(cell, true) {
            return None;
        }
        let value = self.value(rule, at);
        let tested = Term::bind(Term::unary(cell), value.clone(), Term::Bool(false));
        Some(Dollar::bound(value).apply(tested))
    }

    fn reached(&mut self, rule: usize, at: usize) -> Option<Term> {
        if let Some(guard) = self.reached.get(&(rule, at)) {
            return Some(guard.clone());
        }
        let mut tests = Vec::new();
        for before in 0..at {
            let Some(cell) = self.filled(rule, before) else {
                continue;
            };
            if self.binds(rule, before) {
                tests.extend(self.bound(before));
            }
            let test = match self.ir.inputs[before].field.is_some() {
                true if self.binds(rule, before) => self.rooted(rule, before, cell),
                true => None,
                false if !SourceInfo::parses(cell, false) => None,
                false if Self::reads(cell) => {
                    Some(self.dollar(rule, before).apply(Term::text(cell)))
                }
                false => Some(Term::text(cell)),
            };
            tests.push(test.map_or(Term::Bool(false), Term::truth));
        }
        if tests.is_empty() {
            return None;
        }
        let test = Term::all(tests);
        // A failed comparison is a miss in a graph. Inlining it into a
        // later output would instead turn that output into an error. Keep
        // strict policy faults and site-labelled draws in their own program.
        if self.ir.profile.strict() || test.any(&SourceInfo::draws) {
            return Some(test);
        }
        // Equal, read-only predicates share one evaluation within this binding phase.
        // Bound field indices are part of the term, including the carried dollar.
        if let Some(slot) = self.tests.get(&test) {
            self.reached.insert((rule, at), slot.clone());
            return Some(slot.clone());
        }
        let Ok(program) = LaneProgram::compile_term(&test, 0) else {
            return Some(test);
        };
        let slot = Term::field(self.ir.inputs.len() + self.guards.steps.len());
        if !program.program().has_dynamic_scope() && !program.program().draws {
            self.tests.insert(test, slot.clone());
        }
        self.guards.steps.push(Guard::Test(Box::new(program)));
        self.reached.insert((rule, at), slot.clone());
        Some(slot)
    }
}
