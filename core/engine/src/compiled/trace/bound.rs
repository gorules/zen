//! Detached edits for a successful decision path. Keep the caller's choice
//! of scope, the actual child sites and the values that will appear on the
//! wire. No access to the input or execution frame is needed at encode time.
use super::chain::Series;
use super::collect::NodeT;
use super::core;
use super::native;
use super::rows::{self, REFERENCE_FROM};
use super::value::{self, FastMap, Obj, Val};
use crate::compiled::census::Census;
use rust_decimal::Decimal;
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
        calls: Vec<Series>,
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

impl Output {
    pub fn write(&self, out: &mut String) {
        if matches!(self, Self::Default) {
            return;
        }
        out.push_str(",\"output\":");
        match self {
            Self::Default => unreachable!(),
            Self::From(label) => {
                out.push_str("{\"$from\":\"");
                out.push_str(label);
                out.push_str("\"}");
            }
            Self::Exact(label, v) => {
                let start = out.len();
                v.write(out);
                if out.len() - start >= r#"{"$from":""}"#.len() + label.len() {
                    out.truncate(start);
                    out.push_str("{\"$from\":\"");
                    out.push_str(label);
                    out.push_str("\"}");
                }
            }
            Self::Patch(patch) => patch.write(out),
            Self::Literal(v) => v.write(out),
            Self::Priced {
                literal,
                candidates,
            } => {
                let start = out.len();
                for candidate in candidates {
                    let at = out.len();
                    candidate.write(out);
                    if at == start {
                        continue;
                    }
                    if out.len() - at < at - start {
                        out.drain(start..at);
                    } else {
                        out.truncate(at);
                    }
                }
                let at = out.len();
                literal.write(out);
                if out.len() - at <= at - start {
                    out.drain(start..at);
                } else {
                    out.truncate(at);
                }
            }
        }
    }
}

impl Bound {
    pub fn project<'a>(
        state: &mut super::batch::Projection<'_, 'a>,
        root: &crate::compiled::graph::link::Sites,
        index: usize,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'a>,
        request: Option<&Variable>,
    ) -> Option<(Box<Self>, bool)> {
        use super::native::Kind;
        let top = request.is_some();
        if event.facts.iter().any(|f| f.skipped || f.host.is_some())
            || !node.looped && event.facts.len() != 1
        {
            return None;
        }
        let input = state.reader.get(&event.input);
        let output = state.reader.get(&event.output);
        let mut writer = rows::RowWriter::new(&root.template);
        let projected = match node.kind {
            Kind::Decision => {
                let output = writer.project_output(&mut state.capture, &input, &output, request)?;
                let (scope, selected) = Scope::select(node, &input)?;
                let items = if node.looped {
                    selected.as_array()
                } else {
                    None
                };
                let items = items.as_ref().map(|v| v.borrow());
                let mut calls = Vec::with_capacity(event.facts.len());
                for (i, fact) in event.facts.iter().enumerate() {
                    if fact.children.is_empty() || node.looped && fact.reused {
                        return None;
                    }
                    let request = if node.looped {
                        items
                            .as_ref()
                            .and_then(|v| v.get(i))
                            .unwrap_or(&Variable::Null)
                    } else {
                        &selected
                    };
                    let level = state.child(root, index, &fact.children, true);
                    calls.push(Series::bind_child(&level, request, &mut state.capture)?);
                }
                Census::domain("trace projected calls", calls.len(), size_of::<Series>());
                let reused = !node.looped && event.facts[0].reused;
                Self {
                    output,
                    detail: Detail::Decision {
                        scope,
                        calls,
                        reused,
                    },
                }
            }
            Kind::Table if !top => {
                let output = writer.project_output(&mut state.capture, &input, &output, request)?;
                let mut hits = Vec::new();
                let mut ends = Vec::new();
                for fact in &event.facts {
                    if !fact.children.is_empty() {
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
                Census::domain("trace nested table hits", hits.len(), size_of::<u32>());
                Self {
                    output,
                    detail: Detail::Table { hits, ends },
                }
            }
            _ => return None,
        };
        Some((Box::new(projected), output.is_object()))
    }

    pub fn expression<'a>(
        state: &mut super::batch::Projection<'_, 'a>,
        root: &crate::compiled::graph::link::Sites,
        node: &NodeT,
        event: &crate::compiled::runtime::Event<'a>,
        values: &[Variable],
    ) -> Option<Box<Self>> {
        let output = state.reader.get(&event.output);
        let map = output.as_object()?;
        let map = map.borrow();
        if node.exprs.len() != values.len() {
            return None;
        }
        let detached = values
            .iter()
            .map(|v| state.capture.detach(v))
            .collect::<Option<Vec<_>>>()?;
        let exact = node.exprs.iter().zip(values).all(|((_, key), v)| {
            map.get_str(key)
                .is_some_and(|actual| native::stable_equal(actual, v))
        });
        let source = if !exact {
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
            let inherited = |key: &str| {
                node.order
                    .binary_search_by(|result| node.exprs[result.ordinal].1.as_ref().cmp(key))
                    .is_err()
            };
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
            rows::RowWriter::from_results(&mut state.capture, &output, "input+results")?
        };
        Census::domain("trace detached results", values.len(), 0);
        Some(Box::new(Self {
            output: source,
            detail: Detail::Results(detached),
        }))
    }
}
