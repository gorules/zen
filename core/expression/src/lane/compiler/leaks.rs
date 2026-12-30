//! The records and lists of the input which a value hands on. A write to such
//! a value reaches the input as well.
use super::{Key, Loop, F, L};
use crate::functions::FunctionKind;
use crate::lexer::Operator;
use crate::parser::Node;
use std::cell::RefCell;

type Assigned<'a> = [(&'a Node<'a>, &'a Node<'a>)];

/// A place of the input which can be reached below a value. Items count as
/// their list, on both sides.
#[derive(Clone, Debug, PartialEq)]
pub struct Leak {
    /// The fields of the value which lead there.
    pub at: Vec<Key>,
    /// Whether that goes through a list, where no path can write.
    pub listed: bool,
    /// Whether it is in a record which was put together from others, so that a
    /// write to a field of the value stays there.
    pub merged: bool,
    pub from: Vec<Key>,
}
impl Leak {
    /// Whether a write to this path below the value changes the input.
    pub fn takes(&self, path: &[Key]) -> bool {
        let own = self.at.len() + usize::from(self.merged);
        !self.listed && own < path.len() && path.starts_with(&self.at)
    }
}

#[derive(Default)]
pub(super) struct Leaks<'a> {
    items: Vec<(Option<&'a str>, Vec<Vec<Key>>)>,
    at: Vec<Key>,
    listed: bool,
    merged: bool,
    found: Vec<Leak>,
    looked: Vec<Vec<Key>>,
}
impl<'a> Leaks<'a> {
    /// The leaks of a value, and the places which are looked at as a whole to
    /// compute it.
    pub fn of(n: &'a Node<'a>) -> (Vec<Leak>, Vec<Vec<Key>>) {
        let mut leaks = Self::default();
        leaks.value(n);
        (leaks.found, leaks.looked)
    }
    /// Whether an assignment writes into a record which has another name.
    pub fn written(n: &Node<'a>) -> bool {
        let lists = RefCell::new(Vec::<&'a Assigned<'a>>::new());
        n.walk(|n| {
            if let Node::Assignments { list, .. } = n {
                lists.borrow_mut().push(*list)
            }
        });
        lists.into_inner().into_iter().any(Self::shared)
    }
    fn shared(list: &'a Assigned<'a>) -> bool {
        let known: Vec<_> = (list.iter())
            .map(|(key, v)| (Self::key(key), Self::of(v).0))
            .collect();
        known.iter().enumerate().any(|(j, (path, _))| {
            let record = &path[..path.len() - 1];
            let named = |leak: &Leak| record.starts_with(&leak.from);
            (0..j).any(|i| {
                let (key, leaks) = &known[i];
                record.starts_with(key) && leaks.iter().any(|v| v.takes(&path[key.len()..]))
                    || record.first() == key.first()
                        && known[i + 1..=j].iter().any(|(_, v)| v.iter().any(named))
            })
        })
    }
    fn key(n: &Node) -> Vec<Key> {
        match n {
            Node::String(key) => key.split('.').map(Key::from).collect(),
            _ => vec![Key::default()],
        }
    }
    fn below(&mut self, listed: bool, visit: impl FnOnce(&mut Self)) {
        let before = self.listed;
        self.listed |= listed;
        visit(self);
        self.listed = before
    }
    fn look(&mut self, n: &'a Node<'a>) {
        let looked = self.sources(n);
        self.looked.extend(looked)
    }
    /// Where the leaks come from which were found since.
    fn origins(&self, known: usize) -> Vec<Vec<Key>> {
        self.found[known..].iter().map(|v| v.from.clone()).collect()
    }
    #[cfg_attr(not(target_family = "wasm"), recursive::recursive)]
    fn value(&mut self, n: &'a Node<'a>) {
        match n {
            Node::Identifier(_) | Node::Pointer | Node::Root | Node::Member { .. } => {
                for from in self.sources(n) {
                    self.found.push(Leak {
                        at: self.at.clone(),
                        listed: self.listed,
                        merged: self.merged,
                        from,
                    })
                }
            }
            Node::Closure { body, .. } | Node::Parenthesized(body) => self.value(body),
            Node::Slice { node, .. } => self.value(node),
            Node::Unary { node, .. } => self.value(node),
            Node::Conditional {
                condition,
                on_true,
                on_false,
            } => {
                self.look(condition);
                self.value(on_true);
                self.value(on_false)
            }
            Node::Binary {
                left,
                operator: Operator::Logical(L::NullishCoalescing),
                right,
            } => {
                self.value(left);
                self.value(right)
            }
            Node::Binary { left, right, .. } => {
                self.look(left);
                self.look(right)
            }
            Node::TemplateString(parts) => parts.iter().for_each(|n| self.look(n)),
            Node::Array(items) => self.below(true, |v| items.iter().for_each(|n| v.value(n))),
            Node::Object(fields) => {
                for (key, n) in *fields {
                    let depth = self.at.len();
                    if let Node::String(key) = key {
                        self.at.push(Key::from(*key))
                    }
                    self.value(n);
                    self.at.truncate(depth)
                }
            }
            Node::Assignments { list, output } => match output {
                None => {
                    for (key, n) in *list {
                        let depth = self.at.len();
                        self.at.extend(Self::key(key));
                        self.value(n);
                        self.at.truncate(depth)
                    }
                }
                Some(output) => {
                    let known = self.found.len();
                    self.value(output);
                    let names: Vec<_> = list.iter().map(|(key, _)| Self::key(key)).collect();
                    let local = |v: &Leak| {
                        let mut names = names.iter();
                        v.from.is_empty() || names.any(|key| key.first() == v.from.first())
                    };
                    let passes = self.found[known..].iter().any(local);
                    let known = self.found.len();
                    list.iter().for_each(|(_, n)| self.value(n));
                    if !passes {
                        self.found.truncate(known)
                    }
                }
            },
            Node::FunctionCall { kind, arguments } => match (kind, arguments) {
                (FunctionKind::Closure(kind), [list, body, ..]) => {
                    let alias = match body {
                        Node::Closure { alias, .. } => *alias,
                        _ => None,
                    };
                    let items = match kind {
                        Loop::Filter => {
                            let known = self.found.len();
                            self.below(true, |v| v.value(list));
                            self.origins(known)
                        }
                        _ => self.sources(list),
                    };
                    self.items.push((alias, items));
                    match kind {
                        Loop::Map | Loop::FlatMap => self.below(true, |v| v.value(body)),
                        _ => self.look(body),
                    }
                    self.items.pop();
                }
                (
                    FunctionKind::Internal(F::Merge | F::MergeDeep | F::Flatten | F::Values),
                    arguments,
                ) => {
                    let before = std::mem::replace(&mut self.merged, true);
                    for n in *arguments {
                        let known = self.found.len();
                        match n {
                            Node::Array(items) => items.iter().for_each(|n| self.value(n)),
                            n => self.value(n),
                        }
                        let looked = self.origins(known);
                        self.looked.extend(looked)
                    }
                    self.merged = before
                }
                (FunctionKind::Internal(F::Len), arguments) => arguments.iter().for_each(|n| {
                    self.sources(n);
                }),
                (_, arguments) => arguments.iter().for_each(|n| self.look(n)),
            },
            _ => {}
        }
    }
    /// Where a value comes from, with the items of a list as the list.
    fn sources(&mut self, n: &'a Node<'a>) -> Vec<Vec<Key>> {
        match n {
            Node::Root => vec![vec![]],
            Node::Pointer => match self.items.last() {
                Some((_, sources)) => sources.clone(),
                None => vec![vec![]],
            },
            Node::Identifier(name) => {
                let item = self.items.iter().rfind(|(alias, _)| *alias == Some(*name));
                item.map_or_else(|| vec![vec![Key::from(*name)]], |(_, v)| v.clone())
            }
            Node::Member { node, property } => {
                let mut sources = self.sources(node);
                if let Node::String(key) = property {
                    (sources.iter_mut()).for_each(|path| path.push(Key::from(*key)))
                }
                sources
            }
            n => {
                let known = self.found.len();
                self.value(n);
                self.found.drain(known..).map(|v| v.from).collect()
            }
        }
    }
}
