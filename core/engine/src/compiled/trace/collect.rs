use super::value::write_str;
use smallvec::SmallVec;
use std::rc::Rc;
use std::sync::Arc;
use zen_types::decision::{DecisionNode, DecisionNodeKind};
use zen_types::variable::Variable;

pub type Slot = u32;

pub struct Template {
    pub(crate) nodes: Vec<Option<NodeT>>,
}

pub(crate) struct NodeT {
    pub(crate) node: Arc<DecisionNode>,
    pub(crate) rows: Vec<String>,
    pub(crate) statements: Vec<Arc<str>>,
    pub(crate) head: String,
    pub(crate) bare: Option<String>,
    pub(crate) key: String,
    pub(crate) results_at: Option<String>,
    pub(crate) items: Option<String>,
    pub(crate) at: Option<Arc<str>>,
    pub(crate) items_at: Option<Arc<str>>,
    pub(crate) source: String,
    pub(crate) distinct: bool,
    pub(crate) extended: Vec<usize>,
    pub(crate) exprs: Vec<(Arc<str>, Arc<str>)>,
}

impl NodeT {
    fn new(node: Arc<DecisionNode>) -> Self {
        let mut rows = Vec::new();
        let mut statements = Vec::new();
        match &node.kind {
            DecisionNodeKind::DecisionTableNode { content } => {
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
                for (end, _) in e.key.match_indices('.') {
                    if let Some(copy) = seen.get_mut(&e.key[..end]).and_then(Option::take) {
                        extended.push(copy);
                    }
                }
                let copy = super::native::plain_path(&e.value).then_some(exprs.len());
                distinct &= seen.insert(&e.key, copy).is_none();
                exprs.push((e.id.clone(), e.key.clone()));
            }
        }
        let (kind, attrs) = super::native::Kind::of(&node);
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
        let results_at = attrs
            .and_then(|a| a.output_path.as_deref())
            .map(super::core::dotted)
            .filter(|segs| !segs.is_empty())
            .map(|segs| {
                let mut text = String::from(",\"resultsAt\":");
                write_str(&super::core::to_ptr(&segs), &mut text);
                text
            });
        let mut source = String::from("nodes");
        super::core::escape_seg(&node.id, &mut source);
        source.push_str("/output");
        let at = attrs.and_then(|a| a.output_path.clone());
        let items_at = attrs
            .and_then(|a| a.input_field.clone())
            .filter(|f| super::native::plain_path(f));
        let items = attrs
            .and_then(|a| a.input_field.as_deref())
            .filter(|f| super::native::plain_path(f))
            .map(|f| {
                let mut text = String::from(",\"items\":");
                write_str(&super::core::dot_to_ptr(f), &mut text);
                text
            });
        Self {
            node,
            rows,
            statements,
            head,
            bare,
            key,
            results_at,
            items,
            at,
            items_at,
            source,
            distinct,
            extended,
            exprs,
        }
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

impl Template {
    pub fn new<I: IntoIterator<Item = Option<Arc<DecisionNode>>>>(nodes: I) -> Self {
        Self {
            nodes: nodes.into_iter().map(|n| n.map(NodeT::new)).collect(),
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
}

impl Level {
    pub fn with_capacity(template: Arc<Template>, capacity: usize) -> Self {
        Self {
            template,
            records: Vec::with_capacity(capacity),
        }
    }

    pub fn push(&mut self, record: Record) {
        self.records.push(record);
    }
}
