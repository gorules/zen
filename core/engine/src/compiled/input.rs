//! Adapt inputs at the boundary. A field's validity denotes presence, even
//! when the field stores an explicit null. Keep the original rows for schema
//! checks, opaque values and observation without reconstructing them eagerly.
use super::runtime::Data;
use super::shred::{Normalizer, Shelved, Shredder};
use std::rc::Rc;
use std::sync::{Arc, OnceLock};
use zen_expression::context::EvaluationContext;
use zen_expression::lane::Columns;
use zen_expression::Variable;

#[derive(Clone, Copy)]
pub(super) struct Input<'a, 'c, 's> {
    pub columns: &'c Columns<'a>,
    pub originals: Option<&'s [Variable]>,
    // Carries the logical row mapping, including nested selections.
    pub context: &'s EvaluationContext,
}

impl<'a, 'c, 's> Input<'a, 'c, 's> {
    pub fn native(columns: &'c Columns<'a>, context: &'s EvaluationContext) -> Self {
        Self {
            columns,
            context,
            originals: None,
        }
    }

    pub fn rows(
        columns: &'c Columns<'a>,
        originals: &'s [Variable],
        context: &'s EvaluationContext,
    ) -> Self {
        debug_assert_eq!(columns.rows, originals.len());
        Self {
            columns,
            originals: Some(originals),
            context,
        }
    }

    pub fn row(&self, row: usize) -> Variable {
        match self.originals {
            Some(rows) => rows[row].clone(),
            None => self.columns.row(row),
        }
    }
}

/// Local positions index the compact columns. The same selection scopes the
/// random streams and scatters results, errors and recordings back to callers.
pub(super) struct Selection {
    pub rows: Rc<[usize]>,
    pub context: EvaluationContext,
}

impl Selection {
    pub fn new(rows: Vec<usize>, context: &EvaluationContext) -> Self {
        let rows: Rc<[usize]> = rows.into();
        Self {
            context: context.picked(rows.clone()),
            rows,
        }
    }
}

#[derive(Default)]
pub(super) struct GraphLayouts(OnceLock<Box<[Arc<str>]>>);

// Every public graph invocation sees source text before snapshots and
// schema interpretation. The proof belongs to this invocation alone.
pub(super) struct GraphInput<'a>(Data<'a>);

impl<'a> GraphInput<'a> {
    pub fn native(columns: &Columns<'a>) -> Self {
        Self::normalize(Data::input(columns))
    }

    fn normalize(mut data: Data<'a>) -> Self {
        for (_, field) in data.fields.values_mut() {
            Normalizer::input(field);
        }
        Self(data)
    }

    pub fn into_data(self) -> Data<'a> {
        self.0
    }
}

impl GraphLayouts {
    fn batch(inputs: &[Variable]) -> GraphInput<'static> {
        let fields = Shredder::rows(inputs).into_fields();
        GraphInput::normalize(Data::from_fields(inputs.len(), fields))
    }

    pub fn adapt(&self, inputs: &[Variable]) -> GraphInput<'static> {
        #[cfg(test)]
        if super::controls::Controls::get().batch_layout {
            return Self::batch(inputs);
        }
        let [input] = inputs else {
            return Self::batch(inputs);
        };
        let fields = if matches!(input, Variable::Null) {
            Shelved::whole(inputs)
        } else {
            let fields = Shredder::named_row(input, self.0.get().map_or(&[], |v| v.as_ref()));
            self.0.get_or_init(|| fields.names());
            fields
        };
        GraphInput(Data::from_fields(1, fields.into_fields()))
    }
}

pub(super) fn policy(inputs: &[Variable]) -> Shelved {
    // A null policy request is an empty record. The multi-row shredder
    // already skips null roots, so it can borrow the original slice.
    match inputs {
        [Variable::Null] => Shredder::row(&Variable::empty_object()),
        [input] => Shredder::row(input),
        _ => Shredder::layered(inputs),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiled::controls::Controls;
    use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
    use rust_decimal::Decimal;
    use serde_json::json;
    use zen_expression::DateValue;

    #[test]
    fn singleton_scalar_proof_preserves_decimal_bits_and_presence() {
        let layouts = GraphLayouts::default();
        let mut zero = Decimal::ZERO;
        zero.set_sign_negative(true);
        for (amount, explicit) in [
            (Decimal::MAX, true),
            (zero, false),
            (Decimal::new(12300, 4), true),
        ] {
            let row = Variable::from(json!({"empty":{}}));
            row.dot_insert("nested.amount", Variable::Number(amount));
            if explicit {
                row.dot_insert("optional", Variable::Null);
            }
            inspect::record_columns();
            let result = layouts.adapt(&[row]).into_data().materialize_row(0);
            let log = inspect::columns();
            assert!(!log
                .iter()
                .any(|e| matches!(e, Domain("date source cells inspected", _))));
            let Some(Variable::Number(actual)) = result.dot("nested.amount") else {
                panic!("decimal")
            };
            assert_eq!(actual.serialize(), amount.serialize());
            assert_eq!(result.dot("optional"), explicit.then_some(Variable::Null));
            assert_eq!(result.dot("empty").unwrap().to_value(), json!({}));
        }
        assert_eq!(
            layouts
                .adapt(&[Variable::Null])
                .into_data()
                .materialize_row(0),
            Variable::Null
        );
    }

    #[test]
    fn graph_row_preparation_is_independent_of_policy_and_forced_batch_layouts() {
        let layouts = GraphLayouts::default();
        let day = "2025-03-22";
        let row = Variable::empty_object();
        row.dot_insert("on", DateValue::from_text(day).unwrap());
        let rows = [row];
        let raw = policy(&rows);
        for batch_layout in [false, true, false] {
            let controls = Controls {
                batch_layout,
                ..Default::default()
            };
            inspect::record_columns();
            let data = controls.run(|| layouts.adapt(&rows).into_data());
            let log = inspect::columns();
            assert!(log.contains(&Domain("date source cells inspected", 1)));
            assert!(log.contains(&Domain("source date conversion", 1)));
            let on = data.materialize_row(0).dot("on").unwrap();
            assert!(matches!(on, Variable::String(_)));
            assert_eq!(on.to_value(), day);
            assert!(DateValue::is(&raw.columns().row(0).dot("on").unwrap()));
        }
    }
}
