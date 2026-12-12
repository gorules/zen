use super::format::graph::{cell_field, cell_parts};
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
    pub(crate) rules: Vec<RuleT>,
    pub(crate) statements: Vec<Arc<str>>,
    pub(crate) head: String,
    pub(crate) bare: Option<String>,
    pub(crate) structural: bool,
    pub(crate) key: String,
    pub(crate) results_at: Option<String>,
    pub(crate) touched: Option<Arc<[Arc<str>]>>,
    pub(crate) scoped: bool,
    pub(crate) items: Option<String>,
    pub(crate) looped: bool,
    pub(crate) at: Option<Arc<str>>,
    pub(crate) items_at: Option<Arc<str>>,
    pub(crate) source: String,
    pub(crate) exprs: Vec<(Arc<str>, Arc<str>)>,
}

pub(crate) struct RuleT {
    pub(crate) id: Option<Arc<str>>,
    pub(crate) cells: Vec<(Arc<str>, Arc<str>)>,
    pub(crate) derive: Option<Vec<Arc<str>>>,
    pub(crate) head: String,
    pub(crate) dollar: bool,
    pub(crate) index: usize,
    pub(crate) keyed: bool,
    pub(crate) inputs: Vec<(Arc<str>, Arc<str>)>,
    pub(crate) listed: String,
}

impl RuleT {
    fn build(index: usize, entries: Vec<(Arc<str>, Arc<str>)>) -> Self {
        let mut entries = entries;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries.dedup_by(|b, a| {
            if a.0 == b.0 {
                a.1 = b.1.clone();
                true
            } else {
                false
            }
        });
        let id = entries
            .iter()
            .find(|(k, _)| &**k == "_id")
            .map(|(_, v)| v.clone());
        let cells: Vec<(Arc<str>, Arc<str>)> = entries
            .iter()
            .filter(|(k, _)| id.is_none() || &**k != "_id")
            .cloned()
            .collect();
        let mut derive = Some(Vec::new());
        for (k, _) in &entries {
            if &**k == "_id" {
                continue;
            }
            match (cell_field(k), derive.as_mut()) {
                (Some(f), Some(list)) => list.push(Arc::from(f)),
                _ => derive = None,
            }
        }
        let dollar = cells.iter().any(|(k, _)| k.starts_with('$'));
        let mut head = String::with_capacity(32 + cells.len() * 24);
        head.push('{');
        if let Some(id) = &id {
            head.push_str("\"id\":");
            write_str(id, &mut head);
            head.push(',');
        }
        head.push_str("\"cells\":");
        if dollar {
            head.push_str("{\"$literal\":");
        }
        head.push('{');
        for (i, (k, v)) in cells.iter().enumerate() {
            if i > 0 {
                head.push(',');
            }
            write_str(k, &mut head);
            head.push(':');
            write_str(v, &mut head);
        }
        head.push('}');
        if dollar {
            head.push('}');
        }
        head.push_str(",\"index\":");
        head.push_str(&index.to_string());
        Self {
            id,
            cells,
            derive,
            head,
            dollar,
            index,
            keyed: false,
            inputs: Vec::new(),
            listed: String::new(),
        }
    }

    pub(crate) fn key(&self, at: usize) -> &str {
        let key = &*self.cells[at].0;
        match (self.keyed, cell_parts(key)) {
            (true, Some((_, id))) => id,
            _ => key,
        }
    }

    fn rekey(&mut self) {
        self.keyed = true;
        let mut inputs: Vec<(Arc<str>, Arc<str>)> = self
            .cells
            .iter()
            .filter_map(|(key, _)| cell_parts(key))
            .map(|(field, id)| (Arc::from(id), Arc::from(field)))
            .collect();
        inputs.sort_by(|a, b| a.0.cmp(&b.0));
        self.inputs = inputs;
        self.listed = Self::listing(std::iter::once(&*self));
        let mut head = String::with_capacity(self.head.len());
        head.push('{');
        if let Some(id) = &self.id {
            head.push_str("\"id\":");
            write_str(id, &mut head);
            head.push(',');
        }
        head.push_str("\"cells\":{");
        for at in 0..self.cells.len() {
            if at > 0 {
                head.push(',');
            }
            write_str(self.key(at), &mut head);
            head.push(':');
            write_str(&self.cells[at].1, &mut head);
        }
        head.push_str("},\"index\":");
        head.push_str(&self.index.to_string());
        self.head = head;
    }

    pub(crate) fn union<'r>(rules: impl Iterator<Item = &'r RuleT>) -> Vec<(&'r str, &'r str)> {
        let mut all: Vec<(&str, &str)> = Vec::new();
        for rule in rules {
            for (id, field) in &rule.inputs {
                if !all.iter().any(|(known, _)| *known == &**id) {
                    all.push((id, field));
                }
            }
        }
        all.sort_by(|a, b| a.0.cmp(b.0));
        all
    }

    pub(crate) fn listing<'r>(rules: impl Iterator<Item = &'r RuleT>) -> String {
        let all = Self::union(rules);
        let mut text = String::new();
        if all.is_empty() {
            return text;
        }
        text.push_str(",\"inputs\":{");
        for (i, (id, field)) in all.iter().enumerate() {
            if i > 0 {
                text.push(',');
            }
            write_str(id, &mut text);
            text.push(':');
            write_str(field, &mut text);
        }
        text.push('}');
        text
    }
}

impl NodeT {
    fn new(node: Arc<DecisionNode>) -> Self {
        let mut rules = Vec::new();
        let mut statements = Vec::new();
        match &node.kind {
            DecisionNodeKind::DecisionTableNode { content } => {
                for (index, rule) in content.rules.iter().enumerate() {
                    let mut entries: Vec<(Arc<str>, Arc<str>)> = Vec::new();
                    entries.push((
                        Arc::from("_id"),
                        rule.get("_id").cloned().unwrap_or_else(|| Arc::from("")),
                    ));
                    if let Some(description) = rule.get("_description") {
                        entries.push((Arc::from("_description"), description.clone()));
                    }
                    for input in content.inputs.iter() {
                        let (Some(cell), Some(field)) = (rule.get(&input.id), &input.field) else {
                            continue;
                        };
                        entries.push((Arc::from(format!("{field}[{}]", input.id)), cell.clone()));
                    }
                    rules.push(RuleT::build(index, entries));
                }
            }
            DecisionNodeKind::SwitchNode { content } => {
                statements = content.statements.iter().map(|s| s.id.clone()).collect();
            }
            _ => {}
        }
        let mut known: Vec<(&str, &str)> = Vec::new();
        let mut plain: Vec<&str> = Vec::new();
        let mut keyed = !rules.is_empty();
        for rule in &rules {
            keyed &= !rule.dollar;
            for (key, _) in &rule.cells {
                match cell_parts(key) {
                    Some((field, id)) => match known.iter().find(|(seen, _)| *seen == id) {
                        Some((_, other)) => keyed &= *other == field,
                        None => {
                            keyed &= !id.starts_with('$');
                            known.push((id, field));
                        }
                    },
                    None => plain.push(key),
                }
            }
        }
        keyed &= !known.is_empty()
            && !plain
                .iter()
                .any(|key| known.iter().any(|(id, _)| id == key));
        if keyed {
            rules.iter_mut().for_each(RuleT::rekey);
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
            .filter(|f| super::format::graph::plain_path(f));
        let scoped = attrs.is_some_and(|a| a.input_field.is_some());
        let looped = attrs.is_some_and(|a| {
            matches!(
                a.execution_mode,
                zen_types::decision::TransformExecutionMode::Loop
            )
        });
        let items = attrs
            .and_then(|a| a.input_field.as_deref())
            .filter(|f| super::format::graph::plain_path(f))
            .map(|f| {
                let mut text = String::from(",\"items\":");
                write_str(&super::core::dot_to_ptr(f), &mut text);
                text
            });
        Self {
            id: node.id.clone(),
            node,
            rules,
            statements,
            head,
            bare,
            structural,
            key,
            results_at,
            touched,
            scoped,
            items,
            looped,
            at,
            items_at,
            source,
            exprs,
        }
    }

    fn touched(node: &DecisionNode) -> Option<Arc<[Arc<str>]>> {
        let (attrs, fields): (&zen_types::decision::TransformAttributes, Vec<&str>) =
            match &node.kind {
                DecisionNodeKind::DecisionTableNode { content }
                    if matches!(
                        content.hit_policy,
                        zen_types::decision::DecisionTableHitPolicy::First
                    ) =>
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

    pub fn refs(&self, slot: Slot, rule: u32, input: &Variable) -> Refs {
        let Some(node) = self.node(slot) else {
            return Refs::new();
        };
        let Some(rule) = node.rules.get(rule as usize) else {
            return Refs::new();
        };
        let env = super::native::table_env(&node.node, input);
        let fetched = matches!(env, Variable::Object(_) | Variable::Null);
        rule.cells
            .iter()
            .filter_map(|(k, _)| super::format::graph::cell_field(k))
            .filter(|f| fetched && !f.is_empty())
            .map(|f| (Arc::from(f), super::native::dotted_or_null(&env, f)))
            .collect()
    }

    pub fn refs_with(
        &self,
        slot: Slot,
        rule: u32,
        mut value: impl FnMut(&str) -> Option<Option<Variable>>,
    ) -> Option<Refs> {
        let rule = self.node(slot)?.rules.get(rule as usize)?;
        let mut refs = Refs::new();
        for (k, _) in &rule.cells {
            let Some(field) = super::format::graph::cell_field(k).filter(|f| !f.is_empty()) else {
                continue;
            };
            if let Some(v) = value(field)? {
                refs.push((Arc::from(field), v));
            }
        }
        Some(refs)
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

pub type Refs = SmallVec<[(Arc<str>, Variable); 4]>;

#[derive(Clone)]
pub struct Hit {
    pub rule: u32,
    pub refs: Option<Refs>,
}

#[derive(Clone, Default)]
pub enum Fact {
    #[default]
    None,
    Data(Variable),
    Results(Vec<(Arc<str>, Variable)>),
    Hit(Hit),
    Hits(Vec<Hit>),
    Branches(SmallVec<[u32; 4]>),
    Sub(Rc<Level>),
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

impl Fact {}

impl Hit {}

impl Fact {}

impl Level {}
