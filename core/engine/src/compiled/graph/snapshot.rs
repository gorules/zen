use crate::decision_graph::cleaner::ZEN_RESERVED_PROPERTIES;
use zen_expression::Variable;

// Detach a public result without ever copying hidden history. A host
// returning its input can otherwise duplicate all its predecessors at
// every step, only for clean() to discard those branches afterwards.
pub(super) fn snapshot(var: Variable) -> Variable {
    crate::compiled::runtime::Data::public_value(var, ZEN_RESERVED_PROPERTIES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
        assert!(inspect::columns().is_empty());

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
