use crate::compiled::runtime::Data;
use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use zen_expression::Variable;

pub(super) fn rows<E>(
    data: Data<'_>,
    errors: impl Iterator<Item = Option<E>>,
    public: bool,
) -> Vec<Result<Variable, E>> {
    let isolate = public && data.requires_isolation(ZEN_RESERVED_PROPERTIES);
    let mut values: Vec<_> = errors
        .enumerate()
        .map(|(row, error)| match error {
            Some(error) => Err(error),
            None => Ok(data.materialize_row(row)),
        })
        .collect();
    // The rows now own every selected occurrence. Drop the physical columns
    // and their cached decodings before checking any handle's uniqueness.
    drop(data);
    if isolate {
        Data::isolate_rows(&mut values, ZEN_RESERVED_PROPERTIES);
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(var: Variable) -> Variable {
        rows(Data::whole(vec![var]), std::iter::once(None::<()>), true)
            .pop()
            .unwrap()
            .unwrap()
    }

    #[test]
    fn fresh_shells_transfer_but_nested_shared_values_are_isolated_once() {
        use crate::compiled::runtime::inspect::{self, ColumnEvent::Domain};
        use std::rc::Rc;
        let row = Variable::from(json!({"v":1,"fresh":{"n":2},"$nodes":{}}));
        let ptr = Rc::as_ptr(&row.as_object().unwrap());
        let fresh = Rc::as_ptr(&row.dot("fresh").unwrap().as_object().unwrap());
        inspect::record_columns();
        let output = snapshot(row);
        assert_eq!(ptr, Rc::as_ptr(&output.as_object().unwrap()));
        assert_eq!(
            fresh,
            Rc::as_ptr(&output.dot("fresh").unwrap().as_object().unwrap())
        );
        assert_eq!(output.to_value(), json!({"v":1,"fresh":{"n":2}}));
        let events = inspect::columns();
        assert!(events.contains(&Domain("output containers transferred", 2)));
        assert!(!events
            .iter()
            .any(|e| matches!(e, Domain("output containers copied", _))));

        let item = Variable::from(json!({"n":7,"$nodes":{"hidden":true}}));
        let row = Variable::empty_object();
        row.dot_insert("a", item.clone());
        row.dot_insert("b", Variable::from_array(vec![item.clone(), item.clone()]));
        inspect::record_columns();
        let output = snapshot(row);
        assert!(inspect::columns().contains(&Domain("output containers copied", 1)));
        output.dot_insert("a.n", json!(9).into());
        assert_eq!(
            output.to_value(),
            json!({"a":{"n":9},"b":[{"n":9},{"n":9}]})
        );
        assert_eq!(item.to_value(), json!({"n":7,"$nodes":{"hidden":true}}));
    }

    #[test]
    fn snapshot_skips_history_and_detaches_each_visible_container() {
        let input = Variable::from(json!({"items":[{"v":1,"$nodes":{"hidden":true}}]}));
        // History can point back to the row being cleaned.
        input.dot_insert("$nodes", input.clone());
        let output = snapshot(input.clone());
        input.as_object().unwrap().borrow_mut().remove_str("$nodes");
        assert_eq!(output.to_value(), json!({"items":[{"v":1}]}));
        output
            .dot("items")
            .unwrap()
            .as_array()
            .unwrap()
            .borrow_mut()
            .clear();
        assert_eq!(
            input.to_value(),
            json!({"items":[{"v":1,"$nodes":{"hidden":true}}]})
        );
    }
}
