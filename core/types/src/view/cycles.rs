use crate::variable::Variable;
use ahash::HashMap;
use std::rc::Rc;

/// Finds the records which contain themselves: Tarjan's strongly connected
/// parts of what the values hold.
#[derive(Default)]
pub(super) struct Cycles {
    /// The order of a visit until its part is known, then the part. Values
    /// outside of any cycle have the part `usize::MAX`.
    parts: HashMap<*const (), usize>,
    open: Vec<*const ()>,
    copies: HashMap<*const (), Variable>,
}
impl Cycles {
    /// Whether a value which the record holds leads back to it.
    pub fn close(&mut self, record: &Variable, v: &Variable) -> bool {
        let part = self.visit(record);
        part != usize::MAX && part == self.visit(v)
    }
    /// Copies a value without cycles. What it shares is copied once.
    pub fn copy(&mut self, v: &Variable) -> Variable {
        let Some(address) = Self::address(v) else {
            return v.clone();
        };
        if let Some(copy) = self.copies.get(&address) {
            return copy.clone();
        }
        let copy = match v {
            Variable::Array(a) => {
                Variable::from_array(a.borrow().iter().map(|v| self.copy(v)).collect())
            }
            Variable::Object(o) => {
                let fields = o.borrow();
                let fields = fields.iter().map(|(k, v)| (k.clone(), self.copy(v)));
                Variable::from_object(fields.collect())
            }
            v => v.clone(),
        };
        self.copies.insert(address, copy.clone());
        copy
    }
    fn address(v: &Variable) -> Option<*const ()> {
        match v {
            Variable::Array(a) => Some(Rc::as_ptr(a).cast()),
            Variable::Object(o) => Some(Rc::as_ptr(o).cast()),
            _ => None,
        }
    }
    fn visit(&mut self, v: &Variable) -> usize {
        let Some(address) = Self::address(v) else {
            return usize::MAX;
        };
        if let Some(&part) = self.parts.get(&address) {
            return part;
        }
        let (order, start) = (self.parts.len(), self.open.len());
        self.parts.insert(address, order);
        self.open.push(address);
        let back = match v {
            Variable::Array(a) => a.borrow().iter().map(|v| self.visit(v)).min(),
            Variable::Object(o) => o.borrow().iter().map(|(_, v)| self.visit(v)).min(),
            _ => None,
        };
        let part = match back {
            Some(back) if back < order => return back,
            Some(back) if back == order => usize::MAX - 1 - order,
            _ => usize::MAX,
        };
        let members = self.open.drain(start..);
        self.parts.extend(members.map(|member| (member, part)));
        part
    }
}
