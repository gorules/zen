use super::native::Kind;
use super::shape::TablePlan;
use super::value::write_str;
use crate::compiled::runtime::Data;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_types::decision::{
    DecisionNode, DecisionNodeKind, DecisionTableHitPolicy, TransformExecutionMode,
};
use zen_types::variable::Variable;

pub type Slot = u32;

pub struct Template {
    pub(crate) nodes: Vec<Option<NodeT>>,
    pub(super) mixed_candidates: bool,
}

// Expression results are read in source order, but written in wire key
// order. Repeated keys and row-shaped records need the ordered row format.
pub(super) struct ResultKey {
    pub ordinal: usize,
    pub prefix: String,
}

pub(crate) struct NodeT {
    pub(super) kind: Kind,
    pub(super) looped: bool,
    pub(super) pass: bool,
    pub(super) multiple: bool,
    pub(super) order: Vec<ResultKey>,
    pub(super) flat: bool,
    pub(super) plain_return: bool,
    pub(super) results_tag: bool,
    pub(super) independent: bool,
    pub(super) plain_results: bool,
    pub(super) receiver_keys: Box<[Arc<str>]>,
    pub(super) table: Option<Box<TablePlan>>,
    pub(super) scope: Option<String>,
    pub(crate) node: Arc<DecisionNode>,
    pub(crate) rows: Vec<String>,
    pub(crate) statements: Vec<Arc<str>>,
    pub(crate) head: String,
    pub(crate) bare: Option<String>,
    pub(crate) key: String,
    pub(crate) results_at: Option<String>,
    pub(crate) items: Option<String>,
    pub(super) at: Option<Box<[Arc<str>]>>,
    pub(super) physical: Option<Arc<str>>,
    pub(super) items_at: Option<Box<[Arc<str>]>>,
    pub(crate) source: String,
    pub(crate) distinct: bool,
    pub(crate) extended: Vec<usize>,
    pub(crate) exprs: Vec<(Arc<str>, Arc<str>)>,
}

impl NodeT {
    // Non-flat expressions use the column publication proof. Only a
    // top-level publication has the request needed for inheritance.
    pub(super) fn column_expression(&self, top: bool) -> bool {
        self.independent && (!self.pass || top)
    }

    pub(super) fn wrapped_patch(&self) -> bool {
        self.kind == Kind::Expression && self.pass && !self.looped && self.at.is_some()
    }

    pub(super) fn result_slot(&self, name: &str) -> Option<usize> {
        self.order
            .binary_search_by(|key| self.exprs[key.ordinal].1.as_ref().cmp(name))
            .ok()
            .map(|i| self.order[i].ordinal)
    }

    // All siblings in the wire order share one contiguous "name." prefix.
    // Compare that prefix without constructing a path for every item.
    pub(super) fn result_children(&self, name: &str) -> &[ResultKey] {
        let start = self.order.partition_point(|key| {
            let path = self.exprs[key.ordinal].1.as_ref();
            match path.strip_prefix(name) {
                Some(suffix) => suffix < ".",
                None => path < name,
            }
        });
        let tail = &self.order[start..];
        let len = tail.partition_point(|key| {
            zen_types::path::DotPath::tail(&self.exprs[key.ordinal].1, name).is_some()
        });
        &tail[..len]
    }

    fn new(node: Arc<DecisionNode>) -> Self {
        let mut rows = Vec::new();
        let mut statements = Vec::new();
        let mut multiple = false;
        match &node.kind {
            DecisionNodeKind::DecisionTableNode { content } => {
                multiple = matches!(content.hit_policy, DecisionTableHitPolicy::Collect)
                    || content.outputs.iter().any(|o| o.write_path().1);
                rows = content
                    .rules
                    .iter()
                    .enumerate()
                    .map(|(index, rule)| Self::row(index, rule.get("_id")))
                    .collect();
            }
            DecisionNodeKind::SwitchNode { content } => {
                statements = content.statements.iter().map(|s| s.id.clone()).collect();
            }
            _ => {}
        }
        let mut exprs = Vec::new();
        let mut distinct = true;
        let mut independent = false;
        let mut extended = Vec::new();
        if let DecisionNodeKind::ExpressionNode { content } = &node.kind {
            // A copied object remains a live alias. Record which field
            // snapshots may be extended by subsequent dotted writes.
            let mut seen = ahash::HashMap::<&str, Option<usize>>::default();
            for e in content
                .expressions
                .iter()
                .filter(|e| !e.key.is_empty() && !e.value.is_empty())
            {
                if !seen.is_empty() {
                    for (end, _) in e.key.match_indices('.') {
                        if let Some(copy) = seen.get_mut(&e.key[..end]).and_then(Option::take) {
                            extended.push(copy);
                        }
                    }
                }
                let copy = super::native::plain_path(&e.value).then_some(exprs.len());
                distinct &= seen.insert(&e.key, copy).is_none();
                exprs.push((e.id.clone(), e.key.clone()));
            }
            // Distinct, disjoint paths reconstruct the same tree in either
            // declaration order or V1's sorted result-key order.
            independent = distinct
                && !exprs.is_empty()
                && exprs.iter().all(|(_, key)| {
                    key.split('.').all(zen_types::path::DotPath::plain)
                        && (seen.len() == 1
                            || key
                                .match_indices('.')
                                .all(|(i, _)| !seen.contains_key(&key[..i])))
                });
        }
        let (kind, attrs) = super::native::Kind::of(&node);
        let looped =
            attrs.is_some_and(|a| matches!(a.execution_mode, TransformExecutionMode::Loop));
        let pass = attrs.is_some_and(|a| a.pass_through);
        // A mapped result indistinguishable from an ordered result row
        // needs the value-dependent check in the general writer.
        independent &= !looped || !super::native::result_row_names(&exprs, |(_, k)| k);
        let plain_results = independent
            && exprs
                .iter()
                .all(|(_, key)| zen_types::path::DotPath::plain(key));
        let output = attrs.and_then(|a| a.output_path.as_deref());
        let flat = plain_results && !looped && output.is_none();
        // A reserved name can be a V1 tag. Check the entire declaration
        // once, including fields the caller will later discard.
        let plain_return = flat && !pass && exprs.iter().all(|(_, key)| !key.starts_with('$'));
        let results_tag = flat && pass && super::rows::results_tag_fits(&exprs);
        let mut order = Vec::new();
        if independent {
            let mut sorted: Vec<_> = (0..exprs.len()).collect();
            sorted.sort_unstable_by(|&a, &b| exprs[a].1.cmp(&exprs[b].1));
            for ordinal in sorted {
                let mut prefix = String::new();
                if !order.is_empty() {
                    prefix.push(',');
                }
                write_str(&exprs[ordinal].1, &mut prefix);
                prefix.push(':');
                order.push(ResultKey { ordinal, prefix });
            }
        }
        // Sorted dotted siblings require only one live receiver check.
        // Deeper paths still need the materialized merge proof.
        let mut receiver_keys = Vec::new();
        if independent && pass && !looped && output.is_none() && !plain_results {
            let mut previous = None;
            for key in &order {
                let path = &exprs[key.ordinal].1;
                if let Some((root, tail)) = path.split_once('.') {
                    if tail.contains('.') {
                        receiver_keys.clear();
                        break;
                    }
                    if previous != Some(root) {
                        receiver_keys.push(path.clone());
                        previous = Some(root);
                    }
                }
            }
        }
        let mut bare = String::with_capacity(64);
        bare.push_str("{\"id\":");
        write_str(&node.id, &mut bare);
        if node.name != node.id {
            bare.push_str(",\"name\":");
            write_str(&node.name, &mut bare);
        }
        let head = format!("{bare},\"type\":\"{}\",\"perf\":", kind.name());
        bare.push_str(",\"perf\":");
        let bare = (kind == super::native::Kind::Function).then_some(bare);
        let mut key = String::with_capacity(node.id.len() + 2);
        write_str(&node.id, &mut key);
        let at = output.map(segments);
        let physical = output.filter(|p| !p.is_empty()).map(Data::field_path);
        let results_at = at
            .as_deref()
            .filter(|p| !p.is_empty() && kind == Kind::Expression)
            .map(|path| {
                let mut text = String::from(",\"resultsAt\":");
                write_str(&super::core::to_ptr(path), &mut text);
                text
            });
        let table = match &node.kind {
            DecisionNodeKind::DecisionTableNode { content } => TablePlan::link(
                content,
                looped || multiple,
                pass,
                at.as_deref().unwrap_or_default(),
                physical.as_deref().unwrap_or_default(),
            )
            .map(Box::new),
            _ => None,
        };
        let mut source = String::from("nodes");
        super::core::escape_seg(&node.id, &mut source);
        source.push_str("/output");
        let input = attrs
            .and_then(|a| a.input_field.as_deref())
            .filter(|f| super::native::plain_path(f));
        let items_at = input.map(segments);
        let pointer = items_at.as_deref().map(super::core::to_ptr);
        let scope = pointer.as_deref().map(|f| {
            let mut text = String::from(",\"scope\":");
            write_str(f, &mut text);
            text
        });
        let items = pointer.as_deref().map(|f| {
            let mut text = String::from(",\"items\":");
            write_str(f, &mut text);
            text
        });
        Self {
            kind,
            looped,
            pass,
            multiple,
            order,
            flat,
            plain_return,
            results_tag,
            independent,
            plain_results,
            receiver_keys: receiver_keys.into_boxed_slice(),
            table,
            scope,
            node,
            rows,
            statements,
            head,
            bare,
            key,
            results_at,
            items,
            at,
            physical,
            items_at,
            source,
            distinct,
            extended,
            exprs,
        }
    }

    pub(super) fn check_mixed(&self) -> bool {
        self.kind == Kind::Expression && self.pass && self.looped && self.items_at.is_some()
    }

    pub(super) fn selected(&self, input: &Variable) -> Option<Variable> {
        super::native::vpath(input, self.items_at.as_deref()?)
    }

    fn row(index: usize, id: Option<&Arc<str>>) -> String {
        let index = itoa::Buffer::new().format(index).to_owned();
        match id.filter(|id| !id.is_empty()) {
            None => index,
            Some(id) => {
                let mut text = String::with_capacity(id.len() + index.len() + 20);
                text.push_str("{\"index\":");
                text.push_str(&index);
                text.push_str(",\"id\":");
                write_str(id, &mut text);
                text.push('}');
                text
            }
        }
    }
}

fn segments(path: &str) -> Box<[Arc<str>]> {
    if path.is_empty() {
        return Box::default();
    }
    path.split('.').map(Arc::from).collect()
}

impl Template {
    pub fn new<I: IntoIterator<Item = Option<Arc<DecisionNode>>>>(nodes: I) -> Self {
        let nodes: Vec<_> = nodes.into_iter().map(|n| n.map(NodeT::new)).collect();
        let mixed_candidates = nodes.iter().flatten().any(NodeT::check_mixed);
        Self {
            nodes,
            mixed_candidates,
        }
    }

    pub(crate) fn node(&self, slot: Slot) -> Option<&NodeT> {
        self.nodes.get(slot as usize)?.as_ref()
    }
}

#[derive(Clone, Default)]
pub enum Fact {
    #[default]
    None,
    Data(Variable),
    Results(Vec<(Arc<str>, Variable)>),
    Hit(u32),
    Hits(SmallVec<[u32; 4]>),
    Branches(SmallVec<[u32; 4]>),
    // A repeated call observes the original computation at a new call
    // site. Its descendants have no additional execution time.
    Sub {
        level: Rc<Level>,
        reused: bool,
    },
    Items(Rc<[Fact]>),
}

#[derive(Clone)]
pub struct Record {
    pub slot: Slot,
    pub parents: SmallVec<[Slot; 4]>,
    pub input: Variable,
    pub output: Variable,
    pub ns: u64,
    pub fact: Fact,
}

#[derive(Clone)]
pub struct Level {
    pub template: Arc<Template>,
    pub records: Vec<Record>,
    // Only the compact writer requests an inherited suffix. Script traces
    // always request full snapshots of every input and output.
    pub(super) inherited: Option<Arc<[super::chain::Step]>>,
    // A successful root prefix may have an explicit continuation. Keep
    // only the preceding outputs actually used by the continuation.
    pub(super) prefix: Option<Arc<super::chain::Series>>,
    pub(super) sources: Vec<(Slot, Variable)>,
}
