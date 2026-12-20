//! Link the same ordered requirements for row diagnostics and native admission.
//! A plan keeps schema facts only. Layout-specific probes hold raw ordinals,
//! never a column, decoded value, request, date reader or reference pool.
use super::artifact::{Artifact, StoreOps};
use super::validator::DateTexts;
use super::Key;
use crate::compiled::census::Census;
use crate::compiled::runtime::{ColumnSlot, Prefix, RawLayout};
use crate::policy::queries::dependency::DataModelPaths;
use crate::policy::queries::scope::EntityForm;
use crate::policy::refs::RefPoolIndex;
use crate::workspace::EvaluationError;
use std::sync::Arc;
use zen_expression::lane::{Bits, Column, Columns, Values};
use zen_expression::Variable;

pub(super) struct Requirements {
    goals: Arc<[Key]>,
    pub(super) unknown: Option<Key>,
    checks: Box<[Requirement]>,
    pub(super) nested: bool,
}

struct Requirement {
    path: Key,
    primary: Probe,
    alternate: Option<Probe>,
}

impl Requirements {
    pub(super) fn link(artifact: &Artifact, goals: Arc<[Key]>) -> Self {
        let goals = if goals.is_empty() {
            artifact.sinks.clone()
        } else {
            goals
        };
        let graph = &artifact.eval_graph;
        let unknown = goals.iter().find(|goal| !graph.contains(goal)).cloned();
        let mut checks = Vec::new();
        let mut nested = artifact.input_schema.has_paths();
        if unknown.is_none() {
            let visible = &artifact.members;
            let entity_form = EntityForm::new(&artifact.entity_sources);
            let paths = &artifact.data_model_paths;
            for path in graph.reachable_input_paths(&goals, visible) {
                if entity_form
                    .rewrite(&path)
                    .is_some_and(|p| graph.written_at(&p, visible))
                {
                    continue;
                }
                let alternate = path.split_once('.').and_then(|(entity, rest)| {
                    let src = artifact.entity_sources.get(entity)?;
                    Some(Probe::link(paths, format!("{}.{}", src.path, rest).into()))
                });
                nested |= path.contains('.');
                checks.push(Requirement {
                    primary: Probe::link(paths, path.clone()),
                    alternate,
                    path,
                });
            }
            checks.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        }
        Census::domain("policy requirements linked", checks.len(), 0);
        Self {
            goals,
            unknown,
            checks: checks.into_boxed_slice(),
            nested: nested && artifact.targets.is_empty(),
        }
    }

    pub(super) fn roots(&self) -> &[Key] {
        if self.unknown.is_some() {
            &[]
        } else {
            &self.goals
        }
    }

    pub(super) fn validated(
        &self,
        artifact: &Artifact,
        input: &Variable,
        texts: &DateTexts,
    ) -> Result<Variable, EvaluationError> {
        let schema = &artifact.input_schema;
        let converted = schema.convert_input(input, texts);
        let input = converted.as_ref().unwrap_or(input);
        let store = if artifact.reference_fields.is_empty() {
            input.shallow_clone()
        } else {
            input.depth_clone(1)
        };
        // Validate IDs and hydrate using the same pool of live handles.
        let pools = (!artifact.targets.is_empty()).then(|| {
            Census::domain("policy reference pools", artifact.targets.len(), 0);
            RefPoolIndex::from_input(&store, artifact.targets.iter().cloned())
        });
        let errors = schema.validate(&store, pools.as_ref());
        if !errors.is_empty() {
            return Err(EvaluationError::InputValidationFailed { errors });
        }
        if let Some(pools) = pools {
            store.hydrate_references(&artifact.reference_fields, &pools);
        }
        let missing: Vec<_> = self
            .checks
            .iter()
            .filter(|check| {
                check.primary.missing(&store, 0)
                    && check
                        .alternate
                        .as_ref()
                        .is_none_or(|other| other.missing(&store, 0))
            })
            .map(|check| check.path.clone())
            .collect();
        if !missing.is_empty() {
            return Err(EvaluationError::MissingRequiredInputs {
                goals: self.goals.to_vec(),
                missing,
            });
        }
        Ok(store)
    }

    pub(super) fn bind(
        &self,
        raw: &RawLayout<'_>,
        columns: &Columns<'_>,
        layers: &[ColumnSlot],
    ) -> Checks {
        Census::domain("policy requirements bound", self.checks.len(), 0);
        Checks(
            self.checks
                .iter()
                .map(|check| {
                    let primary = check.primary.bind(raw, columns, layers);
                    let alternate = check
                        .alternate
                        .as_ref()
                        .map(|other| other.bind(raw, columns, layers));
                    (primary, alternate)
                })
                .collect(),
        )
    }

    pub(super) fn admit(&self, checks: &Checks, columns: &Columns<'_>, sure: &mut [bool]) {
        for (check, (primary, alternate)) in self.checks.iter().zip(&checks.0) {
            if primary.always(columns) || alternate.as_ref().is_some_and(|a| a.always(columns)) {
                continue;
            }
            let mut dropped = 0;
            for (row, keep) in sure.iter_mut().enumerate() {
                if *keep
                    && primary.missing(&check.primary, columns, row)
                    && alternate
                        .as_ref()
                        .zip(check.alternate.as_ref())
                        .is_none_or(|(other, probe)| other.missing(probe, columns, row))
                {
                    *keep = false;
                    dropped += 1;
                }
            }
            if dropped > 0 && Census::on() {
                Census::record(
                    format!("policy unsure | requirement | {}", check.path),
                    dropped,
                    0,
                );
            }
        }
    }
}

struct Probe {
    segments: Box<[Key]>,
    prefixes: Box<[Prefix]>,
    optional: Option<usize>,
}

impl Probe {
    fn link(paths: &DataModelPaths, path: Key) -> Self {
        let optional = paths.optional_steps(&path).iter().rposition(|step| *step);
        let segments = path.split('.').map(Key::from).collect();
        let prefixes = Prefix::ancestors(&path)
            .chain(std::iter::once(Prefix::whole(path.clone())))
            .collect();
        Self {
            segments,
            prefixes,
            optional,
        }
    }

    fn required(&self, depth: usize) -> bool {
        self.optional.is_none_or(|last| last < depth)
    }

    fn missing(&self, input: &Variable, start: usize) -> bool {
        let mut current = input.shallow_clone();
        for (depth, segment) in self.segments.iter().enumerate().skip(start) {
            let Some(object) = current.as_object() else {
                return false;
            };
            let next = object
                .borrow()
                .get_str(segment)
                .map(Variable::shallow_clone);
            match next {
                Some(Variable::Null) | None => return self.required(depth),
                Some(v) => current = v,
            }
        }
        false
    }

    fn members(&self, mut column: Column<'_>, depth: usize) -> Option<Box<[usize]>> {
        let mut members = Vec::new();
        for segment in &self.segments[depth + 1..] {
            while let Values::Dict { values, .. } = column.values {
                column = values.column();
            }
            let Values::Struct { fields, .. } = column.values else {
                break;
            };
            let mut matching = fields
                .iter()
                .enumerate()
                .filter(|(_, (name, _))| *name == segment.as_ref());
            let Some((index, (_, field))) = matching.next() else {
                break;
            };
            // Ambiguous literal members still use the row validator.
            if matching.next().is_some() {
                return None;
            }
            members.push(index);
            column = *field;
        }
        Some(members.into_boxed_slice())
    }

    fn bind(&self, raw: &RawLayout<'_>, columns: &Columns<'_>, layers: &[ColumnSlot]) -> Route {
        // Ancestor edits use row diagnostics. Repeated declarations of
        // one path share a depth. If it is absent only the last
        // optional ancestor can make the remaining suffix unnecessary.
        let exact = self.prefixes.iter().enumerate().find_map(|(i, path)| {
            let slot = raw.first(path)?;
            layers.binary_search(&slot).is_err().then_some((i, slot))
        });
        let end = self.segments.len() - 1;
        let depth = exact.map_or(end, |(i, _)| i);
        let parent = self.optional.map(|i| {
            if i >= depth {
                Box::default()
            } else {
                raw.below(&self.prefixes[i]).collect()
            }
        });
        let read = if let Some((depth, slot)) = exact {
            if let Some(slots) = raw.repeated(&self.prefixes[depth]) {
                let choices = slots
                    .iter()
                    .map(|&slot| (slot, self.members(slot.read(columns), depth)))
                    .collect();
                Read::Repeated { depth, choices }
            } else if let Some(members) = self.members(slot.read(columns), depth) {
                Read::Exact {
                    slot,
                    depth,
                    members,
                    last: depth == end,
                }
            } else {
                Read::Row
            }
        } else {
            Read::Below(raw.below(&self.prefixes[end]).collect())
        };
        Route { parent, read }
    }
}

pub(super) struct Checks(Box<[(Route, Option<Route>)]>);

struct Route {
    parent: Option<Box<[ColumnSlot]>>,
    read: Read,
}

enum Read {
    Row,
    Repeated {
        depth: usize,
        choices: Box<[(ColumnSlot, Option<Box<[usize]>>)]>,
    },
    Exact {
        slot: ColumnSlot,
        depth: usize,
        members: Box<[usize]>,
        last: bool,
    },
    Below(Box<[ColumnSlot]>),
}

impl Route {
    fn always(&self, columns: &Columns<'_>) -> bool {
        let full = |col: Column<'_>| {
            !matches!(col.values, Values::Decimal128(_) | Values::Temporal(_))
                && col
                    .validity
                    .is_none_or(|(bits, offset)| Bits::full(bits, offset, columns.rows))
        };
        match &self.read {
            Read::Row | Read::Repeated { .. } => false,
            Read::Below(slots) => slots.iter().any(|slot| full(slot.read(columns))),
            Read::Exact { slot, last, .. } => {
                let column = slot.read(columns);
                // Actual dictionary keys, numeric conversion, bytes and
                // dynamic values can decode to null even on a valid row.
                full(column)
                    && column.len() >= columns.rows
                    && match column.values {
                        Values::Struct { .. } => *last,
                        Values::I64(_)
                        | Values::Dec(_)
                        | Values::Strs(_)
                        | Values::List { .. }
                        | Values::Bool { .. }
                        | Values::Date(_) => true,
                        _ => false,
                    }
            }
        }
    }

    fn missing(&self, probe: &Probe, columns: &Columns<'_>, row: usize) -> bool {
        let absent = || {
            self.parent
                .as_ref()
                .is_none_or(|slots| slots.iter().any(|slot| slot.read(columns).valid(row)))
        };
        let (mut column, mut depth, members) = match &self.read {
            Read::Row => return true,
            Read::Repeated { depth, choices } => {
                let Some((slot, members)) = choices
                    .iter()
                    .find(|(slot, _)| slot.read(columns).valid(row))
                else {
                    return absent();
                };
                let Some(members) = members else {
                    return true;
                };
                (slot.read(columns), *depth, members)
            }
            Read::Below(slots) => {
                return !slots.iter().any(|slot| slot.read(columns).valid(row)) && absent();
            }
            Read::Exact {
                slot,
                depth,
                members,
                ..
            } => (slot.read(columns), *depth, members),
        };
        if !column.valid(row) {
            return absent();
        }
        let mut at = row;
        let mut next = members.iter();
        loop {
            if !column.valid(at) {
                return probe.required(depth);
            }
            if let Values::Dict { values, .. } = column.values {
                let Some(code) = column.code(at) else {
                    return probe.required(depth);
                };
                column = values.column();
                at = code;
                continue;
            }
            if column.null(at) {
                return probe.required(depth);
            }
            depth += 1;
            if depth == probe.segments.len() {
                return false;
            }
            match column.values {
                Values::Struct { fields, .. } => {
                    let Some(&slot) = next.next() else {
                        return probe.required(depth);
                    };
                    column = fields[slot].1;
                }
                Values::Any(values) => return probe.missing(&values[at], depth),
                _ => return false,
            }
        }
    }
}
