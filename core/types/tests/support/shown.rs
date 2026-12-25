use serde_json::{json, Value};
use std::rc::Rc;

use super::Variable;

/// A value as text, where a record inside itself is named and not repeated.
pub fn shown(v: &Variable) -> Value {
    fn walk(v: &Variable, above: &mut Vec<usize>) -> Value {
        match v {
            Variable::Array(a) => a.borrow().iter().map(|v| walk(v, above)).collect(),
            Variable::Object(o) => {
                let at = Rc::as_ptr(o) as *const () as usize;
                if above.contains(&at) {
                    return json!("(itself)");
                }
                above.push(at);
                let fields = o.borrow();
                let fields = fields.iter().map(|(k, v)| (k.to_string(), walk(v, above)));
                let record = fields.collect();
                above.pop();
                record
            }
            v => json!(v),
        }
    }
    walk(v, &mut vec![])
}
