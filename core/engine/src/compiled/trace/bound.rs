//! Detached edits for a successful decision path. Keep the caller's choice
//! of scope, the actual child sites and the values that will appear on the
//! wire. No access to the input or execution frame is needed at encode time.
use super::chain::{Argument, Caller, Exit, Returned, Series};
use super::collect::NodeT;
use super::core;
use super::native;
use super::publication::Collection;
use super::rows::{self, REFERENCE_FROM};
use super::value::{self, FastMap, Obj, Val};
use crate::compiled::census::Census;
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;

pub(super) struct Bound {
    pub output: Output,
    pub detail: Detail,
}

pub(super) enum Detail {
    Decision {
        scope: Scope,
        calls: SmallVec<[Series; 1]>,
        reused: bool,
    },
    Results(Vec<Literal>),
    Table {
        hits: Vec<u32>,
        ends: Vec<usize>,
    },
}

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Input,
    Field,
    Items,
}

impl Scope {
    pub fn select(node: &NodeT, input: &Variable) -> Option<(Self, Variable)> {
        let selected = node.selected(input);
        Some(match selected {
            Some(items @ Variable::Array(_)) if node.looped => (Self::Items, items),
            Some(v) if !node.looped && !native::checked_equal(&v, input)? => (Self::Field, v),
            _ if node.looped => (Self::Input, Variable::Null),
            _ => (Self::Input, input.clone()),
        })
    }

    pub fn write(self, node: &NodeT, out: &mut String) {
        match self {
            Self::Input => {}
            Self::Items => out.push_str(node.items.as_deref().unwrap()),
            Self::Field => out.push_str(node.scope.as_deref().unwrap()),
        }
    }
}

// Intern only *actual* immutable snapshots, including copied result
// subtrees. Keep the owner alive in this local map so two short-lived
// materializations cannot be mistaken for one another.
#[derive(Default)]
pub(super) struct Capture {
    values: FastMap<usize, (Variable, Literal)>,
    names: FastMap<Arc<str>, ()>,
    dependent: usize,
}

#[derive(Clone)]
pub(super) enum Literal {
    Null,
    Bool(bool),
    Num(Decimal),
    Text(Arc<str>),
    Array(Arc<[Literal]>),
    Object(Arc<[(Arc<str>, Literal)]>),
}

impl Capture {
    pub fn detach(&mut self, v: &Variable) -> Option<Literal> {
        self.visit(v, 0, None)
    }

    pub fn output(&mut self, v: &Variable, sources: Option<[&Variable; 2]>) -> Option<Literal> {
        self.visit(v, 0, sources)
    }

    // Wide containers may denote a V1 source. Bind the two actual root
    // sources once. A child with no bound request or a potential reference
    // uses the ordinary source selector. Never share such a guard between
    // two different callers.
    pub fn literal(v: &Variable, sources: Option<[&Variable; 2]>) -> Option<()> {
        for source in sources? {
            if native::checked_equal(source, v)? {
                return None;
            }
            if let Variable::Object(o) = source {
                for (_, child) in o.borrow().iter() {
                    if native::checked_equal(child, v)? {
                        return None;
                    }
                }
            }
        }
        Some(())
    }

    fn visit(
        &mut self,
        v: &Variable,
        depth: usize,
        sources: Option<[&Variable; 2]>,
    ) -> Option<Literal> {
        // Very deep values, host conversions, references and escaped keys
        // need the general writer, including its stack and source guards.
        if depth >= 64 {
            return None;
        }
        let id = match v {
            Variable::Null => return Some(Literal::Null),
            Variable::Bool(b) => return Some(Literal::Bool(*b)),
            Variable::Number(n) => return Some(Literal::Num(*n)),
            Variable::String(s) => return Some(Literal::Text(s.as_str().into())),
            Variable::Dynamic(_) => return None,
            Variable::Array(a) => Rc::as_ptr(a) as usize,
            Variable::Object(o) => Rc::as_ptr(o) as usize,
        };
        if let Some((_, cell)) = self.values.get(&id) {
            Census::domain("trace shared literals", 1, 0);
            return Some(cell.clone());
        }
        let before = self.dependent;
        let cell = match v {
            Variable::Array(a) => {
                let items = a.borrow();
                if items.len() >= REFERENCE_FROM {
                    Self::literal(v, sources)?;
                    self.dependent += 1;
                }
                Literal::Array(
                    items
                        .iter()
                        .map(|x| self.visit(x, depth + 1, sources))
                        .collect::<Option<_>>()?,
                )
            }
            Variable::Object(o) => {
                let fields = o.borrow();
                native::Members::bind(&fields)?;
                if fields.len() >= REFERENCE_FROM {
                    Self::literal(v, sources)?;
                    self.dependent += 1;
                }
                let mut entries = fields
                    .iter()
                    .map(|(k, x)| {
                        if k.starts_with('$') {
                            return None;
                        }
                        let name = if let Some((name, _)) = self.names.get_key_value(k.as_str()) {
                            name.clone()
                        } else {
                            let name = Arc::<str>::from(k.as_str());
                            self.names.insert(name.clone(), ());
                            name
                        };
                        Some((name, self.visit(x, depth + 1, sources)?))
                    })
                    .collect::<Option<Vec<_>>>()?;
                if fields.shape().is_none() {
                    entries.sort_unstable_by(|a, b| a.0.cmp(&b.0));
                }
                Literal::Object(entries.into())
            }
            _ => unreachable!(),
        };
        if before == self.dependent {
            self.values.insert(id, (v.clone(), cell.clone()));
        }
        Census::domain("trace captured literals", 1, 0);
        Some(cell)
    }
}

impl Literal {
    // The path packer compares the value after JSON round-trip. Its
    // integer and numeric-step strategies depend on the decimal scale.
    pub fn path_value(&self) -> Val {
        match self {
            Self::Num(n) => Val::Num(n.normalize()),
            Self::Array(a) => Val::arr(a.iter().map(Self::path_value).collect()),
            Self::Object(o) => {
                let mut fields = Obj::with_capacity(o.len());
                for (key, v) in o.iter() {
                    fields.insert(Rc::from(key.as_ref()), v.path_value());
                }
                Val::obj(fields)
            }
            _ => self.value(),
        }
    }

    // Only lists long enough to pack need an ordered JSON tree. Keep the
    // original order for ordinary literals and V1's index order for packs.
    fn value(&self) -> Val {
        match self {
            Self::Null => Val::Null,
            Self::Bool(b) => Val::Bool(*b),
            Self::Num(n) => Val::Num(*n),
            Self::Text(s) => Val::str(s),
            Self::Array(a) => Val::arr(a.iter().map(Self::value).collect()),
            Self::Object(o) => {
                let mut fields = Obj::with_capacity(o.len());
                for (key, v) in o.iter() {
                    fields.insert(Rc::from(key.as_ref()), v.value());
                }
                Val::obj(fields)
            }
        }
    }

    pub fn write(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Self::Num(n) => value::write_num(n, out),
            Self::Text(s) => value::write_str(s, out),
            Self::Array(a) => {
                if a.len() >= core::PACK_MIN {
                    let ints = a
                        .iter()
                        .map(|x| match x {
                            Self::Num(n) if n.scale() == 0 => i64::try_from(n.mantissa()).ok(),
                            _ => None,
                        })
                        .collect::<Option<Vec<_>>>();
                    if rows::pack_values(ints, || Some(self.value()), out).is_some() {
                        return;
                    }
                }
                out.push('[');
                for (i, v) in a.iter().enumerate() {
                    if i != 0 {
                        out.push(',');
                    }
                    v.write(out);
                }
                out.push(']');
            }
            Self::Object(o) => {
                out.push('{');
                for (i, (key, v)) in o.iter().enumerate() {
                    if i != 0 {
                        out.push(',');
                    }
                    value::write_str(key, out);
                    out.push(':');
                    v.write(out);
                }
                out.push('}');
            }
        }
    }
}

// Price the same candidates, in the same order, as the ordinary writer.
// The expensive case is a packable array, whose exact size depends on
// the selected runs. Do that work only for a requested wire document.
pub(super) enum Output {
    Default,
    Collection(Box<Collection>),
    Returned(Returned),
    From(&'static str),
    Exact(&'static str, Literal),
    Patch(Patch),
    Literal(Literal),
    Priced {
        literal: Literal,
        candidates: Vec<Patch>,
    },
}

pub(super) struct Patch {
    pub from: Option<&'static str>,
    pub sets: Vec<(String, Literal)>,
    pub deletes: Vec<String>,
}

impl Patch {
    fn path_value(&self) -> Val {
        let mut record = Obj::with_capacity(3);
        if let Some(label) = self.from {
            record.set("$from", Val::str(label));
        }
        if !self.deletes.is_empty() {
            record.set(
                "$delete",
                Val::arr(self.deletes.iter().map(|s| Val::str(s)).collect()),
            );
        }
        if !self.sets.is_empty() {
            let mut sets = Obj::with_capacity(self.sets.len());
            for (path, value) in &self.sets {
                sets.set(path, value.path_value());
            }
            record.set("$set", Val::obj(sets));
        }
        Val::obj(record)
    }

    fn write(&self, out: &mut String) {
        out.push('{');
        let tag = self.from.map(|label| ["\"$from\":\"", label, "\""]);
        let tag = tag.as_ref().map_or(&[][..], |t| t.as_slice());
        rows::write_edits(tag, &self.deletes, &self.sets, out, |v, out| {
            v.write(out);
            true
        });
    }
}

// A path needs the winning payload only. The fixed $from tags remain
// part of the template, including a tag that beat an Exact literal.
#[derive(Clone, Copy)]
pub(super) enum Chosen {
    Literal,
    Patch(usize),
}

impl Output {
    pub fn path_value(&self, chosen: Chosen) -> Option<Val> {
        Some(match (chosen, self) {
            (Chosen::Literal, Self::Returned(body)) => body.path_value(),
            (Chosen::Literal, Self::Exact(_, v) | Self::Literal(v)) => v.path_value(),
            (Chosen::Literal, Self::Priced { literal, .. }) => literal.path_value(),
            (Chosen::Patch(0), Self::Patch(patch)) => patch.path_value(),
            (Chosen::Patch(i), Self::Priced { candidates, .. }) => candidates.get(i)?.path_value(),
            _ => return None,
        })
    }

    pub fn write(&self, out: &mut String) -> Option<Chosen> {
        if matches!(self, Self::Default) || matches!(self, Self::Returned(body) if body.inherited) {
            return None;
        }
        out.push_str(",\"output\":");
        match self {
            Self::Default => unreachable!(),
            Self::Returned(body) => {
                body.write(out);
                Some(Chosen::Literal)
            }
            Self::Collection(body) => {
                // Leave the exact emitted payload in the path template.
                // It may itself contain packed rows.
                body.emit(true, out);
                None
            }
            Self::From(label) => {
                out.push_str("{\"$from\":\"");
                out.push_str(label);
                out.push_str("\"}");
                None
            }
            Self::Exact(label, v) => {
                let start = out.len();
                v.write(out);
                if out.len() - start >= r#"{"$from":""}"#.len() + label.len() {
                    out.truncate(start);
                    out.push_str("{\"$from\":\"");
                    out.push_str(label);
                    out.push_str("\"}");
                    None
                } else {
                    Some(Chosen::Literal)
                }
            }
            Self::Patch(patch) => {
                patch.write(out);
                Some(Chosen::Patch(0))
            }
            Self::Literal(v) => {
                v.write(out);
                Some(Chosen::Literal)
            }
            Self::Priced {
                literal,
                candidates,
            } => {
                let start = out.len();
                let mut chosen = Chosen::Literal;
                for (i, candidate) in candidates.iter().enumerate() {
                    let at = out.len();
                    candidate.write(out);
                    if at == start {
                        chosen = Chosen::Patch(i);
                        continue;
                    }
                    if out.len() - at < at - start {
                        chosen = Chosen::Patch(i);
                        out.drain(start..at);
                    } else {
                        out.truncate(at);
                    }
                }
                let at = out.len();
                literal.write(out);
                if out.len() - at <= at - start {
                    out.drain(start..at);
                    Some(Chosen::Literal)
                } else {
                    out.truncate(at);
                    Some(chosen)
                }
            }
        }
    }
}

impl Bound {
    pub fn project<'s, 'a>(
        state: &mut super::batch::Projection<'s, 'a>,
        root: &crate::compiled::graph::link::Sites,
        index: usize,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'s, 'a>,
        source: Option<Argument<'_, 'a>>,
        prior: Option<Argument<'_, 'a>>,
    ) -> Option<(Box<Self>, bool)> {
        use super::native::Kind;
        let request = source.filter(|s| matches!(s, Argument::Root(..)));
        let top = request.is_some();
        if event.facts.has_skipped_or_host() || !node.looped && event.facts.len() != 1 {
            return None;
        }
        let scalar_return =
            node.kind == Kind::Decision && !node.looped && !node.pass && node.at.is_none();
        let inherited = prior
            .or(source)
            .filter(|_| scalar_return && node.items_at.is_none())
            .and_then(|s| s.scalar(&event.input));
        let frozen;
        let input = if let Some(argument) = inherited {
            argument
        } else {
            frozen = state.reader.get(&event.input);
            Argument::Value(&frozen)
        };
        let mut returned = None;
        let mut collection = None;
        let detail = match node.kind {
            Kind::Decision => {
                let selected;
                let (scope, argument) = if !node.looped && node.items_at.is_none() {
                    (Scope::Input, input)
                } else {
                    let (scope, value) = Scope::select(node, &input.get(&mut state.reader))?;
                    selected = value;
                    (scope, Argument::Value(&selected))
                };
                let items = if node.looped {
                    argument.get(&mut state.reader).as_array()
                } else {
                    None
                };
                let items = items.as_ref().map(|v| v.borrow());
                // The owning Bound is already detached. Store a single
                // invocation there, including a one-item mapped domain.
                let mut calls = SmallVec::<[Series; 1]>::with_capacity(event.facts.len());
                let mut collected = Vec::new();
                let mut reused = false;
                for (i, fact) in event.facts.iter().enumerate() {
                    if node.looped && fact.reused {
                        return None;
                    }
                    reused = fact.reused;
                    let child_input = if node.looped {
                        Argument::Value(
                            items
                                .as_ref()
                                .and_then(|v| v.get(i))
                                .unwrap_or(&Variable::Null),
                        )
                    } else {
                        argument
                    };
                    let caller = Caller {
                        input: child_input,
                        scalar_return,
                    };
                    let (call, exit) = state.call(root, index, fact.children?, caller)?;
                    match exit {
                        // A memoized child may serve a different kind of caller.
                        Exit::Results(terminal) if scalar_return => {
                            returned = Returned::bind(
                                &call,
                                event,
                                &terminal,
                                input,
                                source,
                                &mut state.reader,
                                &mut state.guarded,
                            );
                        }
                        Exit::Collection(terminal) => {
                            collection = Collection::returned(
                                node,
                                event,
                                &call,
                                &terminal,
                                i,
                                &mut collected,
                            );
                        }
                        _ => {}
                    }
                    calls.push(call);
                }
                Detail::Decision {
                    scope,
                    calls,
                    reused,
                }
            }
            Kind::Table if !top => {
                let mut hits = Vec::new();
                let mut ends = Vec::new();
                for fact in event.facts.iter() {
                    if fact.children.is_some() {
                        return None;
                    }
                    for &hit in fact
                        .hits
                        .iter()
                        .take(if node.multiple { usize::MAX } else { 1 })
                    {
                        node.rows.get(hit)?;
                        hits.push(hit as u32);
                    }
                    if node.looped {
                        ends.push(hits.len());
                    }
                }
                collection = Collection::table(node, event, &input.get(&mut state.reader));
                Detail::Table { hits, ends }
            }
            _ => return None,
        };
        let collection = collection.and_then(|body| {
            let input = input.get(&mut state.reader);
            let source = source.map(|s| s.get(&mut state.reader));
            body.bind(
                node,
                &input,
                source.as_ref(),
                &mut state.guarded,
                &mut state.capture,
                event,
            )
        });
        let (output, object) = match (returned, collection) {
            (Some(body), _) => (Output::Returned(body), true),
            (_, Some(body)) => {
                let object = body.object();
                (Output::Collection(Box::new(body)), object)
            }
            (None, None) => {
                let input = input.get(&mut state.reader);
                let request = request.map(|s| s.get(&mut state.reader));
                let output = state.reader.get(&event.output);
                let mut writer = rows::RowWriter::new(&root.template);
                let projected =
                    writer.project_output(&mut state.capture, &input, &output, request.as_ref())?;
                (projected, output.is_object())
            }
        };
        match &detail {
            Detail::Table { hits, .. } => {
                Census::domain("trace nested table hits", hits.len(), size_of::<u32>());
            }
            Detail::Decision { calls, .. } => {
                Census::domain("trace projected calls", calls.len(), size_of::<Series>());
                if !calls.spilled() && !calls.is_empty() {
                    Census::domain("trace inline call slots", calls.len(), size_of::<Series>());
                }
            }
            Detail::Results(_) => unreachable!(),
        }
        Some((Box::new(Self { output, detail }), object))
    }

    pub fn expression<'a>(
        state: &mut super::batch::Projection<'_, 'a>,
        root: &crate::compiled::graph::link::Sites,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'_, 'a>,
        fact: &crate::compiled::runtime::FactView<'_, 'a>,
        values: &[Variable],
    ) -> Option<Box<Self>> {
        if node.exprs.len() != values.len() {
            return None;
        }
        let detached = values
            .iter()
            .map(|v| state.capture.detach(v))
            .collect::<Option<Vec<_>>>()?;
        let published = (!node.pass || node.results_tag)
            && fact
                .values
                .published(&event.output, &event.input, &node.exprs, node.pass)
            && (!node.pass || Self::inherits_results(&mut state.reader, node, event, values));
        let source = if published {
            Census::domain("trace frozen result publications", 1, 0);
            if node.pass {
                Output::From(rows::INPUT_RESULTS)
            } else {
                Output::Default
            }
        } else {
            Self::price_results(state, root, node, event, values)?
        };
        Census::domain("trace detached results", values.len(), 0);
        Some(Box::new(Self {
            output: source,
            detail: Detail::Results(detached),
        }))
    }

    // A non-null patch under entirely new names cannot delete, merge,
    // retain an equal but different array, or alter a prior field. One
    // surviving field distinguishes input+results from the default.
    fn inherits_results(
        reader: &mut crate::compiled::runtime::Reader,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'_, '_>,
        values: &[Variable],
    ) -> bool {
        if values.iter().any(|v| matches!(v, Variable::Null)) {
            return false;
        }
        let (base, extra) = match event.input.list_base() {
            Some((base, key)) => (reader.get(&base), Some(key)),
            None => (reader.get(&event.input), None),
        };
        let Variable::Object(base) = base else {
            return false;
        };
        let base = base.borrow();
        let Some(members) = native::Members::bind(&base) else {
            return false;
        };
        !base.is_empty()
            && extra.is_none_or(|key| !members.contains(key) && node.result_slot(key).is_none())
            && base.iter().all(|(key, v)| {
                !matches!(v, Variable::Dynamic(_)) && node.result_slot(key.as_str()).is_none()
            })
    }

    fn price_results<'a>(
        state: &mut super::batch::Projection<'_, 'a>,
        root: &crate::compiled::graph::link::Sites,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'_, 'a>,
        values: &[Variable],
    ) -> Option<Output> {
        let output = state.reader.get(&event.output);
        let map = output.as_object()?;
        let map = map.borrow();
        let map = native::Members::bind(&map)?;
        let exact = node.exprs.iter().zip(values).all(|((_, key), v)| {
            map.get(key)
                .is_some_and(|actual| native::stable_equal(actual, v))
        });
        Some(if !exact {
            if !node.pass || !values.iter().any(|v| matches!(v, Variable::Null)) {
                return None;
            }
            let input = state.reader.get(&event.input);
            rows::RowWriter::new(&root.template).project_collision(
                &mut state.capture,
                node,
                values,
                &input,
                &output,
            )?
        } else if map.len() == values.len() {
            Output::Default
        } else {
            // An inherited field and a raw result may alias. Use
            // input+results only after checking their actual union.
            if !node.pass {
                return None;
            }
            let base = state.reader.get(&event.input).as_object()?;
            let base = base.borrow();
            native::Members::bind(&base)?;
            let inherited = |key: &str| node.result_slot(key).is_none();
            let mut count = values.len();
            for (key, before) in base.iter() {
                if inherited(key) {
                    if !map
                        .get(key)
                        .is_some_and(|v| native::stable_equal(v, before))
                    {
                        return None;
                    }
                    count += 1;
                } else if before.is_object() && map.get(key)?.is_object() {
                    // A replacing record can differ from a recursive
                    // merge even when every raw result was preserved.
                    return None;
                }
            }
            if count != map.len() {
                return None;
            }
            rows::RowWriter::from_results(&mut state.capture, &output, rows::INPUT_RESULTS)?
        })
    }
}
