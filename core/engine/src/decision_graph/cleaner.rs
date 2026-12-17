use ahash::{HashSet, HashSetExt};
use zen_types::rccell::RcCell;
use zen_types::variable::Variable;

pub(crate) const ZEN_RESERVED_PROPERTIES: &[&str] = &["$nodes"];

pub(crate) struct VariableCleaner {
    visited: HashSet<usize>,
}

impl VariableCleaner {
    pub fn new() -> Self {
        Self {
            visited: HashSet::new(),
        }
    }

    // Detach a public result without ever copying hidden history. A host
    // returning its input can otherwise duplicate all its predecessors at
    // every step, only for clean() to discard those branches afterwards.
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    pub(crate) fn snapshot(var: &Variable) -> Variable {
        match var {
            Variable::Array(items) => {
                Variable::from_array(items.borrow().iter().map(Self::snapshot).collect())
            }
            Variable::Object(object) => {
                let object = object.borrow();
                if !ZEN_RESERVED_PROPERTIES
                    .iter()
                    .any(|k| object.contains_key_str(k))
                {
                    return Variable::from_object(object.map_values(Self::snapshot));
                }
                let mut visible = object.clone();
                for key in ZEN_RESERVED_PROPERTIES {
                    visible.remove_str(key);
                }
                Variable::from_object(visible.map_values(Self::snapshot))
            }
            _ => var.clone(),
        }
    }

    pub fn clean(&mut self, var: &Variable) {
        match var {
            Variable::Null
            | Variable::Bool(_)
            | Variable::Number(_)
            | Variable::String(_)
            | Variable::Dynamic(_) => {}

            Variable::Array(arr) => {
                let ptr = RcCell::as_ptr(arr) as usize;
                if !self.visited.insert(ptr) {
                    return;
                }

                let items = arr.borrow();
                for item in items.iter() {
                    self.clean(item);
                }
            }

            Variable::Object(obj) => {
                let ptr = RcCell::as_ptr(obj) as usize;
                if !self.visited.insert(ptr) {
                    return;
                }

                let mut map = obj.borrow_mut();
                for key in ZEN_RESERVED_PROPERTIES {
                    map.remove_str(key);
                }

                for (_, value) in map.iter() {
                    self.clean(value);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn snapshot_skips_history_and_detaches_each_visible_container() {
        let input = Variable::from(json!({"items":[{"v":1,"$nodes":{"hidden":true}}]}));
        // History can point back to the row being cleaned.
        input.dot_insert("$nodes", input.clone());
        let output = VariableCleaner::snapshot(&input);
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
