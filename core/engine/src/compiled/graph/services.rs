//! Opaque service bindings. The interpreter of physical instructions
//! supplies already selected arguments, context and observations.
use super::link::Bundle;
use super::{CompiledGraph, Content};
use crate::compiled::host::custom::{CustomDecisionNode, CustomNodeRequest};
use crate::compiled::host::function::v1::FunctionV1NodeHandler;
use crate::compiled::host::function::v2::FunctionV2NodeHandler;
use crate::compiled::host::graph::graph::DecisionGraph;
use crate::compiled::host::input::InputNodeHandler;
use crate::compiled::host::output::OutputNodeHandler;
use crate::compiled::host::{
    NodeContextBase, NodeContextConfig, NodeError, NodeHandlerExtensions, NodeResult,
};
use crate::compiled::runtime::{External, Failure, Host, Pending, PendingMany, Reason};
use crate::loader::DynamicLoader;
use crate::EvaluationError;
use std::cell::OnceCell;
use std::rc::Rc;
use std::sync::Arc;
use zen_expression::Variable;
use zen_types::decision::{
    DecisionNode, DecisionNodeKind as Kind, FunctionNodeContent, InputNodeContent,
    OutputNodeContent,
};

impl CompiledGraph {
    pub(crate) async fn schemas(
        &self,
        content: &Arc<Content>,
        loader: &DynamicLoader,
    ) -> Arc<Content> {
        if !self.dictionaries || content.resolved_schemas.is_some() {
            return content.clone();
        }
        let mut owned = (**content).clone();
        let _ = Box::pin(owned.resolve_schemas(loader)).await;
        Arc::new(owned)
    }
}

pub(super) struct Services<'a, 'g> {
    pub bundle: &'a Bundle<'g>,
    pub extensions: &'a NodeHandlerExtensions,
    pub errors: Vec<NodeError>,
    pub(super) injected: Injected,
}

impl Host for Services<'_, '_> {
    fn project_trace(&self, value: Variable) -> Variable {
        self.injected.visible(value)
    }

    fn injected(&self, history: &Variable) -> bool {
        matches!(history, Variable::Object(nodes)
            if self.injected.0.contains_key(&Rc::as_ptr(nodes)))
    }

    fn invoke(&mut self, site: usize, mut request: External) -> Pending<'_> {
        request.batch = request.context.clone();
        Box::pin(async move {
            self.invoke_many(site, vec![request])
                .await
                .pop()
                .expect("one service response")
        })
    }

    fn invoke_many(&mut self, site: usize, requests: Vec<External>) -> PendingMany<'_> {
        Box::pin(async move {
            let Some(first) = requests.first() else {
                return Vec::new();
            };
            let (graph, index) = self.bundle.coordinate(site);
            let node = &graph.nodes[index];
            let owner = self.bundle.owner(site);
            let content = &self.bundle.contents[owner];
            // The wave context already carries the sparse row selection and
            // all enclosing item ordinals. JS resolves each request from it.
            let mut extensions = self.extensions.scoped(first.batch.clone());
            extensions.depth = first.depth as u8;
            if owner != 0 {
                extensions.stripped_functions = content.stripped_functions.clone();
                #[allow(clippy::arc_with_non_send_sync)]
                let cache = Arc::new(OnceCell::from(content.validator_cache.clone()));
                extensions.validator_cache = cache;
            }
            let config = NodeContextConfig {
                trace: first.trace,
                ..Default::default()
            };
            let enabled = self.bundle.enabled;
            let results = if let Kind::FunctionNode { content } = &node.kind {
                let rows = requests
                    .into_iter()
                    .map(|r| (r.input, enabled.then_some(r.history)))
                    .collect();
                match content {
                    FunctionNodeContent::Version2(function) => {
                        FunctionV2NodeHandler::batch(&node.id, function, &extensions, &config, rows)
                            .await
                    }
                    FunctionNodeContent::Version1(source) => {
                        FunctionV1NodeHandler::batch(
                            &node.id,
                            &node.name,
                            source,
                            &extensions,
                            &config,
                            rows,
                        )
                        .await
                    }
                }
            } else {
                let mut results = Vec::with_capacity(requests.len());
                for request in requests {
                    let base = NodeContextBase {
                        id: node.id.clone(),
                        name: node.name.clone(),
                        input: request.input,
                        nodes: enabled.then_some(request.history),
                        extensions: extensions.scoped(request.context),
                        trace: None,
                        config: config.clone(),
                    };
                    results.push(service(node, content, base, &mut self.injected).await);
                }
                results
            };
            results
                .into_iter()
                .map(|result| match result {
                    Ok(response) => Ok((response.output, response.trace_data)),
                    Err(error) => {
                        self.errors.push(error);
                        Err(Reason::Host(self.errors.len() - 1))
                    }
                })
                .collect()
        })
    }
}

// An echo can forward the injected history to another node. The live
// result must retain it. Keep a weak identity until trace projection so
// a later pass-through hides only the same top-level context object.
type Context = std::cell::RefCell<zen_types::variable::VariableMap>;

#[derive(Default)]
pub(super) struct Injected(ahash::HashMap<*const Context, std::rc::Weak<Context>>);

impl Injected {
    fn remember(&mut self, output: &Variable, history: Option<&Variable>) {
        if let (Variable::Object(output), Some(Variable::Object(history))) = (output, history) {
            if matches!(output.borrow().get_str("$nodes"), Some(Variable::Object(nodes)) if Rc::ptr_eq(nodes, history))
            {
                self.0.insert(Rc::as_ptr(history), Rc::downgrade(history));
            }
        }
    }

    fn visible(&self, value: Variable) -> Variable {
        if let Variable::Object(output) = &value {
            let object = output.borrow();
            if matches!(object.get_str("$nodes"), Some(Variable::Object(nodes)) if self.0.contains_key(&Rc::as_ptr(nodes)))
            {
                let mut visible = object.clone();
                visible.remove_str("$nodes");
                return Variable::from_object(visible);
            }
        }
        value
    }
}

async fn service(
    node: &DecisionNode,
    content: &Content,
    mut base: NodeContextBase,
    injected: &mut Injected,
) -> NodeResult {
    match &node.kind {
        Kind::CustomNode { content } => {
            let result = base
                .extensions
                .custom_node()
                .handle(CustomNodeRequest {
                    input: NodeContextBase::joined(&base.input, base.nodes.as_ref()),
                    node: CustomDecisionNode {
                        id: node.id.clone(),
                        name: node.name.clone(),
                        kind: content.kind.clone(),
                        config: content.config.clone(),
                    },
                })
                .await?;
            if base.config.trace {
                injected.remember(&result.output, base.nodes.as_ref());
            }
            Ok(result)
        }
        Kind::InputNode { .. } | Kind::OutputNode { .. } => {
            if let Some(message) = content
                .schema_failures
                .as_ref()
                .and_then(|m| m.get(&node.id))
            {
                return base.error(message.to_string());
            }
            let resolved = content
                .resolved_schemas
                .as_ref()
                .and_then(|m| m.get(&node.id));
            if let Some((_, salt)) = resolved {
                base.config.validation_salt = *salt;
            }
            let schema = resolved.map(|(schema, _)| schema.clone());
            match &node.kind {
                Kind::InputNode { content } => {
                    let input = InputNodeContent {
                        schema: schema.or_else(|| content.schema.clone()),
                    };
                    DecisionGraph::handle(base, input, InputNodeHandler).await
                }
                Kind::OutputNode { content } => {
                    let output = OutputNodeContent {
                        schema: schema.or_else(|| content.schema.clone()),
                    };
                    DecisionGraph::handle(base, output, OutputNodeHandler).await
                }
                _ => unreachable!(),
            }
        }
        _ => unreachable!("only external services have host operands"),
    }
}

impl Services<'_, '_> {
    pub(super) fn error(&self, failure: &Failure) -> Rc<EvaluationError> {
        let site = failure.site.expect("graph fault has a coordinate");
        let (graph, index) = self.bundle.coordinate(site);
        let id = graph.nodes[index].id.clone();
        Rc::new(NodeError::new(id, self.reason(failure)).failure())
    }

    fn reason(&self, failure: &Failure) -> String {
        use crate::compiled::exact::Failure as Message;
        if let Some(child) = &failure.child {
            return self.reason(child);
        }
        match &failure.reason {
            Reason::Host(id) => self.errors[*id].source.to_string(),
            Reason::Depth => EvaluationError::DepthLimitExceeded.to_string(),
            Reason::Message(message) => message.to_string(),
            Reason::InvalidList => "Expected an array".to_owned(),
            Reason::Evaluation(error) => {
                let (graph, index) = self
                    .bundle
                    .coordinate(failure.site.expect("expression site"));
                if failure.stage != usize::MAX {
                    if let Kind::ExpressionNode { content } = &graph.nodes[index].kind {
                        let source = content
                            .expressions
                            .iter()
                            .filter(|e| !e.value.is_empty() && !e.key.is_empty())
                            .nth(failure.stage)
                            .map(|e| e.value.as_ref())
                            .unwrap_or_default();
                        return Message::expression(source);
                    }
                }
                Message::input(error)
            }
        }
    }

    pub(super) fn host_trace(&self, failure: &Failure) -> Option<Variable> {
        match &failure.reason {
            Reason::Host(id) => self
                .errors
                .get(*id)?
                .trace
                .as_ref()
                .map(Variable::deep_clone),
            _ => None,
        }
    }
}

#[test]
fn echo_trace_omits_only_the_injected_history() {
    let history = Variable::empty_object();
    let output = Variable::empty_object();
    output.dot_insert("$nodes", history.clone());
    output.dot_insert("data", Variable::Bool(true));
    let mut injected = Injected::default();
    injected.remember(&output, Some(&history));
    let visible = injected.visible(output.clone());
    assert!(visible.dot("$nodes").is_none());
    assert_eq!(visible.dot("data"), Some(Variable::Bool(true)));
    assert!(output.dot("$nodes").is_some());
    let independent = Variable::empty_object();
    output.dot_insert("$nodes", independent);
    assert!(injected.visible(output).dot("$nodes").is_some());
}
