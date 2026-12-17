//! Graph fields that read a preceding reference depend on which earlier
//! cells were reached and whether the field evaluated successfully. Only a
//! successful field lookup is cached. A later rule can retry after a miss.
use super::{Bound, Table, TableIr, TableOut};
use crate::nodes::decision_table::{index::TableIndex, DecisionTableNodeHandler};
use ahash::HashMap;
use fixedbitset::FixedBitSet;
use smallvec::SmallVec;
use std::sync::Arc;
use zen_expression::{lane::SourceInfo, Isolate, Variable};
use zen_types::decision::{DecisionTableContent, DecisionTableHitPolicy};
pub(super) struct Ordered {
    content: DecisionTableContent,
    index: Option<TableIndex>,
}

impl Ordered {
    fn candidates(&self, isolate: &mut Isolate) -> Option<FixedBitSet> {
        let index = self.index.as_ref()?;
        let mut rows: Option<FixedBitSet> = None;
        // Visit every indexed field in input order, even if no rows remain.
        // The last reference is observable by subsequent cells through $.
        for (column, input) in index.columns.iter().zip(self.content.inputs.iter()) {
            let (Some(column), Some(field)) =
                (column, input.field.as_deref().filter(|f| !f.is_empty()))
            else {
                continue;
            };
            isolate.set_reference(field).ok()?;
            let value = isolate.get_reference(field)?;
            if matches!(value, Variable::Dynamic(_)) {
                return None;
            }
            let mut matches = column.fallback.clone();
            if let Some(hit) = column.rows_for(&value) {
                matches.union_with(hit);
            }
            match &mut rows {
                None => rows = Some(matches),
                Some(rows) => rows.intersect_with(&matches),
            }
        }
        rows
    }

    fn outputs(
        &self,
        rule: &HashMap<Arc<str>, Arc<str>>,
        isolate: &mut Isolate,
        include_scalars: bool,
        split: bool,
    ) -> Option<(Option<Variable>, Vec<(usize, Variable)>)> {
        let scalars = include_scalars.then(Variable::empty_object);
        let mut collects = Vec::new();
        for (column_idx, output) in self.content.outputs.iter().enumerate() {
            let (path, collect) = output.write_path();
            let collect = split && collect;
            if path.is_empty() || (!collect && !include_scalars) {
                continue;
            }
            let Some(rule_value) = rule.get(&output.id) else {
                continue;
            };
            if rule_value.is_empty() {
                continue;
            }

            let value = isolate.run_standard(rule_value).ok()?.deep_clone();
            if collect {
                collects.push((column_idx, value));
            } else if let Some(scalars) = &scalars {
                scalars.dot_insert(path, value);
            }
        }
        Some((scalars, collects))
    }
}

impl Table {
    // V1 prepares a loaded child automatically. Its index initializes
    // references before testing cells, which is observable through $.
    pub fn bind_index(&mut self, content: &DecisionTableContent, previous: Option<&TableIndex>) {
        use crate::nodes::decision_table::index::MIN_INDEX_ROWS;
        let observes = self.ordered()
            || (content.rules.len() >= MIN_INDEX_ROWS
                && content.rules.iter().any(|r| {
                    r.values()
                        .any(|s| s.contains('$') && SourceInfo::reads_dollar(s))
                }));
        if !observes && previous.is_none() {
            return;
        }
        let index = TableIndex::build(&content.inputs, &content.rules);
        let inherited = previous.filter(|i| i.columns.len() <= content.inputs.len());
        if observes && index.is_some() || index.is_none() && inherited.is_some() {
            self.ordered = Some(Box::new(Ordered {
                content: content.clone(),
                index: index.or_else(|| inherited.cloned()),
            }));
            self.stable = false;
        }
    }

    pub fn ordered(&self) -> bool {
        self.ordered.is_some()
    }

    pub fn graph(site: &str, table: &DecisionTableContent) -> Result<Self, String> {
        let sequential = table
            .inputs
            .iter()
            .filter_map(|i| i.field.as_deref())
            .any(|s| {
                (s.contains('$')
                    && (SourceInfo::reads_dollar(s) || SourceInfo::whole_root(s, false)))
                    || s.contains('#')
                    || s.contains(';')
            })
            || table
                .rules
                .iter()
                .any(|r| r.values().any(|s| s.contains("$root")))
            || table.rules.iter().flat_map(|r| r.values()).any(|cell| {
                cell.contains(';')
                    || (cell.contains(" as ") && cell.contains('$'))
                    || cell
                        .as_bytes()
                        .windows(2)
                        .any(|pair| pair[0] == b'#' && pair[1].is_ascii_digit())
            });
        let ordered = sequential
            || table
                .inputs
                .iter()
                .any(|i| table.outputs.iter().any(|o| o.id == i.id));
        let mut compiled = Self::compile_fields(TableIr::graph(table).at(site), ordered)?;
        if ordered {
            compiled.ordered = Some(Box::new(Ordered {
                content: table.clone(),
                index: None,
            }));
            compiled.stable = false;
        }
        Ok(compiled)
    }

    pub(super) fn walk(&self, ordered: &Ordered, bound: &Bound) -> Vec<TableOut> {
        let table = &ordered.content;
        // The graph plan privatizes input containers for assignment programs.
        // Ordered cells must see the same receivers as subsequent nodes.
        let mut isolate = if self.programs().iter().any(|p| p.program().shared_writes) {
            Isolate::new().with_owned_lane()
        } else {
            Isolate::new().with_lane(true)
        };
        let mut hits = bound
            .probe
            .as_ref()
            .map(|_| vec![SmallVec::<[u32; 4]>::new(); bound.rows()]);
        let collect = matches!(table.hit_policy, DecisionTableHitPolicy::Collect);
        let split = !collect && table.outputs.iter().any(|o| o.write_path().1);
        let values = bound
            .scopes()
            .iter()
            .enumerate()
            .map(|(row, scope)| {
                isolate.set_lane_context(bound.context.at(row));
                // A null, array or scalar input cannot store history as a field.
                // Bind locals separately, just as for ordinary graph nodes.
                isolate.set_environment(scope.base().clone());
                for (name, value) in scope.locals() {
                    isolate.set_local(name.clone(), value.clone());
                }
                let mut fields = None;
                let mut arrays = if split {
                    vec![Vec::new(); table.outputs.len()]
                } else {
                    Vec::new()
                };
                let mut outputs = Vec::new();
                let candidates = ordered.candidates(&mut isolate);
                let indexer = candidates.as_ref().and(ordered.index.as_ref());
                for (index, rule) in table.rules.iter().enumerate() {
                    if candidates.as_ref().is_some_and(|c| !c.contains(index)) {
                        continue;
                    }
                    if !table.inputs.iter().enumerate().all(|(at, input)| {
                        indexer.is_some_and(|ix| ix.decides(at, index))
                            || DecisionTableNodeHandler::cell_passes(rule, input, &mut isolate)
                    }) {
                        continue;
                    }
                    let Some((scalar, items)) =
                        ordered.outputs(rule, &mut isolate, fields.is_none(), split)
                    else {
                        continue;
                    };
                    if let Some(hits) = hits.as_mut() {
                        hits[row].push(index as u32)
                    }
                    if collect {
                        outputs.push(scalar.unwrap());
                        continue;
                    }
                    if let Some(value) = scalar {
                        fields = Some(value)
                    }
                    if !split {
                        break;
                    }
                    for (at, value) in items {
                        arrays[at].push(value)
                    }
                }
                if collect {
                    return TableOut::Value(Variable::from_array(outputs));
                }
                let Some(output) = fields else {
                    return TableOut::Value(Variable::Null);
                };
                for (col, items) in table.outputs.iter().zip(arrays) {
                    let (path, collect) = col.write_path();
                    if collect && !path.is_empty() {
                        output.dot_insert(path, Variable::from_array(items));
                    }
                }
                TableOut::Value(output)
            })
            .collect();
        if let Some(probe) = &bound.probe {
            if collect || split {
                probe.record_hits(hits)
            } else if let Some(hits) = hits {
                probe.record_first(hits.iter().map(|h| h.first().copied()).collect())
            }
        }
        values
    }
}
