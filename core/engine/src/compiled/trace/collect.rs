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
    pub(crate) id: Arc<str>,
    pub(crate) rows: Vec<String>,
    pub(crate) statements: Vec<Arc<str>>,
    pub(crate) head: String,
    pub(crate) bare: Option<String>,
    pub(crate) structural: bool,
    pub(crate) key: String,
    pub(crate) results_at: Option<String>,
    pub(crate) touched: Option<Arc<[Arc<str>]>>,
    pub(crate) items: Option<String>,
    pub(crate) at: Option<Arc<str>>,
    pub(crate) items_at: Option<Arc<str>>,
    pub(crate) source: String,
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
        let exprs = match &node.kind {
            DecisionNodeKind::ExpressionNode { content } => content
                .expressions
                .iter()
                .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                .map(|e| (e.id.clone(), e.key.clone()))
                .collect(),
            _ => Vec::new(),
        };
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
        let structural = matches!(
            kind,
            super::native::Kind::Input
                | super::native::Kind::Output
                | super::native::Kind::Table
                | super::native::Kind::Expression
                | super::native::Kind::Switch
        );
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
        let touched = Self::touched(&node);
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
            id: node.id.clone(),
            node,
            rows,
            statements,
            head,
            bare,
            structural,
            key,
            results_at,
            touched,
            items,
            at,
            items_at,
            source,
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

    fn touched(node: &DecisionNode) -> Option<Arc<[Arc<str>]>> {
        let (attrs, fields): (&zen_types::decision::TransformAttributes, Vec<&str>) =
            match &node.kind {
                DecisionNodeKind::DecisionTableNode { content }
                    if matches!(
                        content.hit_policy,
                        zen_types::decision::DecisionTableHitPolicy::First
                    ) || content.transform_attributes.output_path.is_some() =>
                {
                    (
                        &content.transform_attributes,
                        content.outputs.iter().map(|o| o.write_path().0).collect(),
                    )
                }
                DecisionNodeKind::ExpressionNode { content } => (
                    &content.transform_attributes,
                    content
                        .expressions
                        .iter()
                        .filter(|e| !e.key.is_empty() && !e.value.is_empty())
                        .map(|e| &*e.key)
                        .collect(),
                ),
                _ => return None,
            };
        let single = matches!(
            attrs.execution_mode,
            zen_types::decision::TransformExecutionMode::Single
        );
        if !attrs.pass_through || (!single && attrs.output_path.is_none()) {
            return None;
        }
        let fields: Vec<&str> = match attrs.output_path.as_deref() {
            Some(path) => vec![path],
            None => fields,
        };
        let mut tops: Vec<Arc<str>> = Vec::with_capacity(fields.len());
        for field in fields {
            let top = field.split('.').next().unwrap_or_default();
            if top.is_empty() || top.starts_with('$') {
                return None;
            }
            if !tops.iter().any(|t| &**t == top) {
                tops.push(Arc::from(top));
            }
        }
        Some(tops.into())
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

    pub fn touched(&self, slot: Slot) -> Option<&Arc<[Arc<str>]>> {
        self.node(slot)?.touched.as_ref()
    }

    pub fn statement(&self, slot: Slot, id: &str) -> Option<u32> {
        self.node(slot)?
            .statements
            .iter()
            .position(|s| &**s == id)
            .map(|p| p as u32)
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

impl Fact {
    pub fn sub(level: Level) -> Self {
        Self::Sub {
            level: Rc::new(level),
            reused: false,
        }
    }

    pub fn reused(&self) -> Option<Self> {
        match self {
            Self::Sub { level, .. } => Some(Self::Sub {
                level: level.clone(),
                reused: true,
            }),
            _ => None,
        }
    }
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
